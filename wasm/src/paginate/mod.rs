//! Pagination + content stream generation + final PDF assembly.
//!
//! Page layout (PDF coords, origin bottom-left):
//!   margin_top band
//!   header band   (height header_h_pt)
//!   content band  (height content_h_pt)  <- nodes drawn here
//!   footer band   (height footer_h_pt)
//!   margin_bottom band
//!
//! content_h_pt = pageHeight - margins - header_h_pt - footer_h_pt.
//! Document y is CSS px (top-left origin); each page covers a content_h_px slice.

use crate::font::{
    encode_cid_with_fallback, encode_winansi, text_width_units, CidFont, EncodedFontKind, FontCtx,
};
use crate::encrypt::PdfSecurity;
use crate::pdf::PdfWriter;
use crate::snapshot::{BoxShadow, FormField, HFSlotSpec, HFSpec, Image, Node, Snapshot, WatermarkSpec};

thread_local! {
    static IN_FIXED_OVERLAY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static CURRENT_PAGE_LEAVES: std::cell::RefCell<Vec<crate::tagged::MarkedLeaf>> =
        const { std::cell::RefCell::new(Vec::new()) };
    static SPAN_CELL_SLICE: std::cell::RefCell<std::collections::HashMap<u32, (f32, f32)>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
}

mod assembler;
mod draw;
#[cfg(test)]
mod tests;

pub use assembler::build_pdf;
use draw::*;

pub const PX_TO_PT: f32 = 0.75;
const ASCENT: f32 = 0.8; // approx Helvetica ascent / em, for baseline placement
const BORDER_SOLID: u8 = 0;
const BORDER_DASHED: u8 = 1;
const BORDER_DOTTED: u8 = 2;
// Concentric-ring approximation of a Gaussian box-shadow. Each entry is
// (blur_fraction, alpha_multiplier): a ring expanded by blur*fraction beyond the
// box, filled at base_alpha*multiplier, painted outermost-to-innermost so the
// overlaps build up toward the box edge.
//
// The multipliers are derived from the Gaussian CDF, not hand-tuned. A blurred
// edge is a step function convolved with a Gaussian of σ = blur/2 (the CSS blur
// radius ≈ 2σ), so the target opacity at distance d outside the box edge is
// O(d) = base * 0.5 * erfc(d / (σ√2)). Solving ring i's alpha from the ratio of
// successive CDF samples — a_i = (o_i - o_{i+1}) / (1 - o_{i+1}) where o_k is
// O at ring k's radius — makes the overlapping fills reproduce that curve: ~0.4
// at the edge, fading smoothly to ~0 at blur*1.5 (Chrome's visible extent). 12
// rings remove the banding the old 5-ring table showed. Alpha depends only on
// base alpha, not blur, keeping the ExtGState key enumeration in sync.
const SHADOW_LAYERS: [(f32, f32); 12] = [
    (0.125, 0.134),
    (0.250, 0.106),
    (0.375, 0.080),
    (0.500, 0.059),
    (0.625, 0.042),
    (0.750, 0.028),
    (0.875, 0.017),
    (1.000, 0.011),
    (1.125, 0.006),
    (1.250, 0.003),
    (1.375, 0.003),
    (1.500, 0.0015),
];

thread_local! {
    pub static DEBUG_LOG: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    static PRECISION: std::cell::Cell<u8> = const { std::cell::Cell::new(2) };
}

pub struct PagePlan {
    pub content: String,
    pub image_ids: Vec<u32>,
    pub links: Vec<LinkAnnotation>,
    /// MediaBox width override (named @page size); None = use pageWidthPt.
    pub media_w: Option<f32>,
    /// MediaBox height override (single-page mode or named @page size); None = use pageHeightPt.
    pub media_h: Option<f32>,
    /// Tagged PDF Marked Content leaves recorded on this page.
    pub marked_leaves: Vec<crate::tagged::MarkedLeaf>,
}

#[derive(Clone)]
struct FormPlacement {
    field: FormField,
    page: u32,
    rect: (f32, f32, f32, f32),
}

const FORM_KIND_TEXT: u8 = 1;
const FORM_KIND_TEXTAREA: u8 = 2;
const FORM_KIND_SELECT: u8 = 3;
const FORM_KIND_CHECKBOX: u8 = 4;
const FORM_KIND_DATE_TIME: u8 = 6;

const FORM_INTERACTIVE_TEXT: u8 = 1;
const FORM_INTERACTIVE_CHOICE: u8 = 2;
const FORM_INTERACTIVE_CHECKBOX: u8 = 3;
const FORM_INTERACTIVE_RADIO: u8 = 4;

const FF_READONLY: u32 = 1;
const FF_REQUIRED: u32 = 1 << 1;
const FF_MULTILINE: u32 = 1 << 12;
const FF_PASSWORD: u32 = 1 << 13;
const FF_RADIO: u32 = 1 << 15;
const FF_COMBO: u32 = 1 << 17;
const FF_MULTISELECT: u32 = 1 << 21;

pub struct LinkAnnotation {
    pub href: String,
    pub rect: [f32; 4],
}

fn precision() -> u8 {
    PRECISION.with(|p| p.get())
}

/// Format an f32 for PDF (trimmed). Never emits "-0".
fn f(x: f32) -> String {
    if x == 0.0 {
        return "0".to_string();
    }
    let p = precision().max(1) as i32;
    let scale = 10f32.powi(p);
    let r = (x * scale).round() / scale;
    if r == 0.0 {
        return "0".to_string();
    }
    // Write directly into a pre-allocated String (avoids the intermediate
    // format! String + trim_end_matches().to_string() allocation chain).
    use core::fmt::Write;
    let mut s = String::with_capacity(8);
    write!(s, "{:.*}", p as usize, r).unwrap();
    // In-place trim of trailing zeros and dangling dot.
    while s.ends_with('0') {
        s.pop();
    }
    if s.ends_with('.') {
        s.pop();
    }
    s
}

fn hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        s.push(HEX[(b >> 4) as usize] as char);
        s.push(HEX[(b & 0x0f) as usize] as char);
    }
    s
}

fn pdf_utf16_hex(text: &str) -> String {
    let mut bytes = Vec::with_capacity(2 + text.len() * 2);
    bytes.extend_from_slice(&[0xFE, 0xFF]);
    for unit in text.encode_utf16() {
        bytes.extend_from_slice(&unit.to_be_bytes());
    }
    hex(&bytes)
}

fn pdf_text_string(text: &str) -> String {
    format!("<{}>", pdf_utf16_hex(text))
}

/// One Info-dictionary entry: UTF-16BE + BOM hex string, applying
/// object-level encryption like any other PDF string. Empty -> omitted.
fn info_entry(w: &PdfWriter, id: u32, key: &str, value: &str) -> String {
    if value.is_empty() {
        String::new()
    } else {
        let mut bytes = Vec::with_capacity(2 + value.len() * 2);
        bytes.extend_from_slice(&[0xFE, 0xFF]);
        for unit in value.encode_utf16() {
            bytes.extend_from_slice(&unit.to_be_bytes());
        }
        format!(" /{} {}", key, w.hex_string(id, &bytes))
    }
}

fn pdf_name_token(name: &str) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else {
            out.push('_');
        }
    }
    if out.is_empty() {
        "Field".to_string()
    } else {
        out
    }
}

fn acro_quadding(text_align: u8) -> u8 {
    match text_align {
        1 => 2,
        2 => 1,
        _ => 0,
    }
}

fn form_field_name(field: &FormField) -> String {
    if field.name.trim().is_empty() {
        format!("field_{}", field.id)
    } else {
        field.name.clone()
    }
}

fn form_flags_for_field(field: &FormField) -> u32 {
    let mut flags = 0_u32;
    if field.readonly || field.disabled {
        flags |= FF_READONLY;
    }
    if field.required {
        flags |= FF_REQUIRED;
    }
    if field.kind == FORM_KIND_TEXTAREA {
        flags |= FF_MULTILINE;
    }
    if field.password {
        flags |= FF_PASSWORD;
    }
    if field.kind == FORM_KIND_SELECT {
        if field.multiple {
            flags |= FF_MULTISELECT;
        } else {
            flags |= FF_COMBO;
        }
    }
    flags
}

fn button_flags_for_field(field: &FormField, radio: bool) -> u32 {
    let mut flags = 0_u32;
    if field.readonly || field.disabled {
        flags |= FF_READONLY;
    }
    if field.required {
        flags |= FF_REQUIRED;
    }
    if radio {
        flags |= FF_RADIO;
    }
    flags
}

fn form_field_page(
    snap: &Snapshot,
    geo: &Geo,
    node: &Node,
    media_h: Option<f32>,
) -> Option<u32> {
    let content_h_px = content_height_px_for_page(snap, geo, media_h);
    if content_h_px <= 0.0 {
        return None;
    }
    if snap.config.single_page {
        return Some(0);
    }
    let start = (node.y / content_h_px).floor().max(0.0) as u32;
    let end = ((node.y + node.h - 1e-3) / content_h_px).floor().max(0.0) as u32;
    if start == end { Some(start) } else { None }
}

fn collect_form_placements(snap: &Snapshot, pages: &[PagePlan]) -> Vec<FormPlacement> {
    if snap.form_fields.is_empty() || pages.is_empty() {
        return Vec::new();
    }
    let geo = compute_geo(snap);
    let node_index_for: std::collections::HashMap<u32, usize> = snap
        .nodes
        .iter()
        .enumerate()
        .map(|(idx, node)| (node.id, idx))
        .collect();
    let mut out = Vec::new();
    for field in &snap.form_fields {
        let Some(&node_idx) = node_index_for.get(&field.node_id) else {
            continue;
        };
        let node = &snap.nodes[node_idx];
        let Some(page) = form_field_page(snap, &geo, node, pages[0].media_h) else {
            continue;
        };
        let page_usize = page as usize;
        if page_usize >= pages.len() {
            continue;
        }
        let page_h_pt = page_height_pt(snap, pages[page_usize].media_h);
        let content_h_px = content_height_px_for_page(snap, &geo, pages[page_usize].media_h);
        let rect = rect_pt(snap, &geo, node, page, content_h_px, page_h_pt);
        if rect.2 <= 0.0 || rect.3 <= 0.0 {
            continue;
        }
        out.push(FormPlacement {
            field: field.clone(),
            page,
            rect,
        });
    }
    out
}

fn inset_form_rect(rect: (f32, f32, f32, f32), field: &FormField) -> (f32, f32, f32, f32) {
    let (x, y, w, h) = rect;
    let top = (field.padding[0] * PX_TO_PT).max(0.0);
    let right = (field.padding[1] * PX_TO_PT).max(0.0);
    let bottom = (field.padding[2] * PX_TO_PT).max(0.0);
    let left = (field.padding[3] * PX_TO_PT).max(0.0);
    let inset_x = x + left.min((w - 2.0).max(0.0));
    let inset_y = y + bottom.min((h - 2.0).max(0.0));
    let inset_w = (w - left - right).max(2.0);
    let inset_h = (h - top - bottom).max(2.0);
    (inset_x, inset_y, inset_w, inset_h)
}

fn checkbox_appearance_stream(w_pt: f32, h_pt: f32, checked: bool) -> Vec<u8> {
    let mut out = String::new();
    out.push_str("q\n");
    out.push_str("1 1 1 rg\n");
    out.push_str(&format!("0 0 {} {} re f\n", f(w_pt), f(h_pt)));
    out.push_str("0 0 0 RG 1 w\n");
    out.push_str(&format!("0.5 0.5 {} {} re S\n", f((w_pt - 1.0).max(0.0)), f((h_pt - 1.0).max(0.0))));
    if checked {
        out.push_str("0 0 0 RG 1.5 w\n");
        let x1 = w_pt * 0.22;
        let y1 = h_pt * 0.52;
        let x2 = w_pt * 0.42;
        let y2 = h_pt * 0.26;
        let x3 = w_pt * 0.78;
        let y3 = h_pt * 0.74;
        out.push_str(&format!(
            "{} {} m {} {} l {} {} l S\n",
            f(x1), f(y1), f(x2), f(y2), f(x3), f(y3)
        ));
    }
    out.push_str("Q\n");
    out.into_bytes()
}

fn radio_appearance_stream(w_pt: f32, h_pt: f32, checked: bool) -> Vec<u8> {
    let mut out = String::new();
    let outer = (w_pt.min(h_pt) * 0.5 - 0.5).max(0.0);
    out.push_str("q\n");
    out.push_str("1 1 1 rg 0 0 0 RG 1 w\n");
    push_rounded_rect_path(
        &mut out,
        (w_pt * 0.5 - outer).max(0.0),
        (h_pt * 0.5 - outer).max(0.0),
        (outer * 2.0).max(0.0),
        (outer * 2.0).max(0.0),
        [outer, outer, outer, outer],
    );
    out.push_str("B\n");
    if checked {
        let inner = outer * 0.5;
        out.push_str("0 0 0 rg\n");
        push_rounded_rect_path(
            &mut out,
            (w_pt * 0.5 - inner).max(0.0),
            (h_pt * 0.5 - inner).max(0.0),
            (inner * 2.0).max(0.0),
            (inner * 2.0).max(0.0),
            [inner, inner, inner, inner],
        );
        out.push_str("f\n");
    }
    out.push_str("Q\n");
    out.into_bytes()
}

fn opacity_key(opacity: f32) -> u16 {
    (opacity.clamp(0.0, 1.0) * 1000.0).round() as u16
}

fn opacity_resource_name(key: u16) -> String {
    format!("GS{}", key)
}

fn collapse_html_whitespace(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut pending_space = false;
    for ch in text.chars() {
        if ch.is_ascii_whitespace() {
            // HTML collapses leading/trailing whitespace away and keeps at most
            // one inter-word space between visible runs.
            pending_space = !out.is_empty();
            continue;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn normalize_text_for_pdf(text: &str, preserve_whitespace: bool) -> String {
    if !preserve_whitespace {
        return collapse_html_whitespace(text);
    }
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\r' | '\n' => {}
            '\t' => out.push_str("    "),
            '\u{000C}' => out.push(' '),
            _ => out.push(ch),
        }
    }
    out
}

fn prepare_text_for_pdf(text: &str, preserve_whitespace: bool) -> String {
    normalize_text_for_pdf(text, preserve_whitespace)
}

fn approx_eq(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.01
}

fn rounded_rect_radii_pt(node: &Node, w: f32, h: f32) -> Option<[f32; 4]> {
    let radius = node.radius?;
    let mut rtl = (radius[0] * PX_TO_PT).max(0.0);
    let mut rtr = (radius[1] * PX_TO_PT).max(0.0);
    let mut rbr = (radius[2] * PX_TO_PT).max(0.0);
    let mut rbl = (radius[3] * PX_TO_PT).max(0.0);
    let max_r = (w.min(h)) / 2.0;
    rtl = rtl.min(max_r);
    rtr = rtr.min(max_r);
    rbr = rbr.min(max_r);
    rbl = rbl.min(max_r);
    if rtl <= 0.0 && rtr <= 0.0 && rbr <= 0.0 && rbl <= 0.0 {
        None
    } else {
        Some([rtl, rtr, rbr, rbl])
    }
}

fn expanded_radii(radii: Option<[f32; 4]>, expand: f32) -> Option<[f32; 4]> {
    radii.map(|[rtl, rtr, rbr, rbl]| {
        [
            (rtl + expand).max(0.0),
            (rtr + expand).max(0.0),
            (rbr + expand).max(0.0),
            (rbl + expand).max(0.0),
        ]
    })
}

fn inset_radii(radii: [f32; 4], inset: f32) -> Option<[f32; 4]> {
    let [rtl, rtr, rbr, rbl] = radii;
    let inner = [
        (rtl - inset).max(0.0),
        (rtr - inset).max(0.0),
        (rbr - inset).max(0.0),
        (rbl - inset).max(0.0),
    ];
    if inner.iter().all(|r| *r <= 0.0) {
        None
    } else {
        Some(inner)
    }
}

fn push_rounded_rect_path(
    out: &mut String,
    x0: f32,
    bottom: f32,
    w: f32,
    h: f32,
    radii: [f32; 4],
) {
    let [rtl, rtr, rbr, rbl] = radii;
    let top = bottom + h;
    let right = x0 + w;
    let k = 0.552_284_8_f32;

    out.push_str(&format!("{} {} m\n", f(x0 + rtl), f(top)));
    out.push_str(&format!("{} {} l\n", f(right - rtr), f(top)));
    if rtr > 0.0 {
        out.push_str(&format!(
            "{} {} {} {} {} {} c\n",
            f(right - rtr + rtr * k),
            f(top),
            f(right),
            f(top - rtr + rtr * k),
            f(right),
            f(top - rtr)
        ));
    }
    out.push_str(&format!("{} {} l\n", f(right), f(bottom + rbr)));
    if rbr > 0.0 {
        out.push_str(&format!(
            "{} {} {} {} {} {} c\n",
            f(right),
            f(bottom + rbr - rbr * k),
            f(right - rbr + rbr * k),
            f(bottom),
            f(right - rbr),
            f(bottom)
        ));
    }
    out.push_str(&format!("{} {} l\n", f(x0 + rbl), f(bottom)));
    if rbl > 0.0 {
        out.push_str(&format!(
            "{} {} {} {} {} {} c\n",
            f(x0 + rbl - rbl * k),
            f(bottom),
            f(x0),
            f(bottom + rbl - rbl * k),
            f(x0),
            f(bottom + rbl)
        ));
    }
    out.push_str(&format!("{} {} l\n", f(x0), f(top - rtl)));
    if rtl > 0.0 {
        out.push_str(&format!(
            "{} {} {} {} {} {} c\n",
            f(x0),
            f(top - rtl + rtl * k),
            f(x0 + rtl - rtl * k),
            f(top),
            f(x0 + rtl),
            f(top)
        ));
    }
    out.push_str("h\n");
}

fn uniform_border_width_pt(node: &Node) -> Option<f32> {
    let border = node.border.as_ref()?;
    if border.w.iter().all(|w| *w > 0.0)
        && approx_eq(border.w[0], border.w[1])
        && approx_eq(border.w[1], border.w[2])
        && approx_eq(border.w[2], border.w[3])
    {
        Some(border.w[0] * PX_TO_PT)
    } else {
        None
    }
}

fn uniform_border_style(node: &Node) -> Option<u8> {
    let border = node.border.as_ref()?;
    if border.s.iter().all(|s| *s == border.s[0]) {
        Some(border.s[0])
    } else {
        None
    }
}

/// Some(rgba) only when all four sides share an identical color (incl. alpha).
/// The rounded-rect fast path strokes the whole outline in one color, so it is
/// valid only under this condition; multi-color borders fall back to per-side.
fn uniform_border_color(node: &Node) -> Option<[f32; 4]> {
    let border = node.border.as_ref()?;
    let c0 = border.c[0];
    if border
        .c
        .iter()
        .all(|c| c.iter().zip(c0.iter()).all(|(a, b)| approx_eq(*a, *b)))
    {
        Some(c0)
    } else {
        None
    }
}

fn dash_pattern_pt(style: u8, width_pt: f32) -> Option<(f32, f32)> {
    match style {
        BORDER_DASHED => {
            let on = (width_pt * 3.0).max(1.0);
            let off = (width_pt * 2.0).max(1.0);
            Some((on, off))
        }
        BORDER_DOTTED => {
            Some((0.0, width_pt * 2.0))
        }
        _ => None,
    }
}

fn set_dash(out: &mut String, style: u8, width_pt: f32) {
    if style == BORDER_DOTTED {
        out.push_str("1 J\n");
    } else {
        out.push_str("0 J\n");
    }

    if let Some((on, off)) = dash_pattern_pt(style, width_pt) {
        out.push_str(&format!("[{} {}] 0 d\n", f(on), f(off)));
    } else {
        out.push_str("[] 0 d\n");
    }
}

fn compute_subtree_bounds(
    snap: &Snapshot,
    children: &[Vec<usize>],
    idx: usize,
    min_y: &mut [f32],
    max_y: &mut [f32],
) {
    let node = &snap.nodes[idx];
    let mut lo = node.y;
    let mut hi = node.y + node.h;
    for &child in children[idx].iter() {
        compute_subtree_bounds(snap, children, child, min_y, max_y);
        lo = lo.min(min_y[child]);
        hi = hi.max(max_y[child]);
    }
    min_y[idx] = lo;
    max_y[idx] = hi;
}

fn build_children(snap: &Snapshot) -> Vec<Vec<usize>> {
    let mut children: Vec<Vec<usize>> = vec![Vec::new(); snap.nodes.len()];
    for (i, n) in snap.nodes.iter().enumerate() {
        if n.parent >= 0 && (n.parent as usize) < snap.nodes.len() {
            children[n.parent as usize].push(i);
        }
    }
    children
}

/// Pagination can move descendant content downward while ancestor box heights
/// stay at their original DOM values. Expand box heights to the deepest child
/// bottom so borders like table section rules do not render at stale positions.
/// Overflow-clipping containers must keep their original DOM height; otherwise
/// clipped descendants incorrectly enlarge the clip rect and leak into later content.
fn expand_box_heights_to_fit_children(snap: &mut Snapshot, children: &[Vec<usize>]) {
    for idx in (0..snap.nodes.len()).rev() {
        if snap.nodes[idx].kind != 0 || children[idx].is_empty() || snap.nodes[idx].overflow_hidden {
            continue;
        }
        let node_top = snap.nodes[idx].y;
        let mut max_bottom = node_top + snap.nodes[idx].h;
        for &child in children[idx].iter() {
            let child = &snap.nodes[child];
            max_bottom = max_bottom.max(child.y + child.h);
            for line in child.lines.iter() {
                max_bottom = max_bottom.max(line.y + line.h);
            }
        }
        if max_bottom > node_top + snap.nodes[idx].h {
            snap.nodes[idx].h = max_bottom - node_top;
        }
    }
}

fn collect_subtree(snap: &Snapshot, children: &[Vec<usize>], root: usize, out: &mut Vec<usize>) {
    out.push(root);
    for &c in children[root].iter() {
        collect_subtree(snap, children, c, out);
    }
}

fn shift_node_y(n: &mut Node, gap: f32) {
    n.y += gap;
    for l in n.lines.iter_mut() {
        l.y += gap;
        l.draw_y += gap;
    }
}

/// Map each node index to its enclosing `TABLE_ROLE_SPAN_CELL` (itself if it is
/// one), or `None` if it is not inside a rowspan > 1 cell.
fn span_cell_owners(snap: &Snapshot) -> Vec<Option<usize>> {
    let mut out = vec![None; snap.nodes.len()];
    for i in 0..snap.nodes.len() {
        let n = &snap.nodes[i];
        if node_table_role(n) == crate::snapshot::TABLE_ROLE_SPAN_CELL {
            out[i] = Some(i);
        } else {
            let p = n.parent;
            if p >= 0 && (p as usize) < i {
                out[i] = out[p as usize];
            }
        }
    }
    out
}

fn shift_lines_from(node: &mut Node, start: usize, gap: f32) {
    if gap == 0.0 {
        return;
    }
    for line in node.lines.iter_mut().skip(start) {
        line.y += gap;
        line.draw_y += gap;
    }
    node.h += gap;
}

/// Shift a subtree (node + descendants) by `gap` in document y.
fn shift_subtree(snap: &mut Snapshot, children: &[Vec<usize>], root: usize, gap: f32) {
    if gap == 0.0 {
        return;
    }
    let mut ids = Vec::new();
    collect_subtree(snap, children, root, &mut ids);
    for &i in ids.iter() {
        shift_node_y(&mut snap.nodes[i], gap);
    }
}

/// Shift the node subtree and every later in-flow node in document order so
/// block-level flow remains stable after pagination moves. Out-of-flow nodes
/// (`position: absolute` / `fixed`) are skipped here and repositioned relative
/// to their containing block once pagination settles.
///
/// A later node with an explicit forced page break (`break-before: page/left/right`)
/// acts as a pagination barrier: if the shifted preceding content still ends above
/// that node's `y`, we stop shifting there so an already-aligned chapter start is
/// not nudged off its page boundary (which would otherwise create a blank page on
/// the next pass).
fn shift_flow_tail(snap: &mut Snapshot, children: &[Vec<usize>], root: usize, gap: f32) {
    if gap == 0.0 {
        return;
    }
    let mut ids = Vec::new();
    collect_subtree(snap, children, root, &mut ids);
    let tail_start = ids.iter().copied().max().map(|v| v + 1).unwrap_or(root + 1);
    // Original top of the moved content: tail nodes inside a rowspan cell that
    // start above it straddle the break and must stretch instead of translate.
    let pivot = ids
        .iter()
        .map(|&idx| {
            let n = &snap.nodes[idx];
            n.lines.iter().fold(n.y, |acc, l| acc.min(l.y))
        })
        .fold(f32::INFINITY, f32::min);
    shift_subtree(snap, children, root, gap);
    let mut max_shifted_bottom = ids
        .iter()
        .map(|&idx| {
            let n = &snap.nodes[idx];
            let mut b = n.y + n.h;
            for l in &n.lines {
                b = b.max(l.y + l.h);
            }
            b
        })
        .fold(0.0_f32, f32::max);

    let owners = span_cell_owners(snap);
    let src_owner = owners[root];
    let mut i = tail_start;
    while i < snap.nodes.len() {
        if node_is_out_of_flow(&snap.nodes[i]) {
            let mut oof = Vec::new();
            collect_subtree(snap, children, i, &mut oof);
            i = oof.iter().copied().max().map(|v| v + 1).unwrap_or(i + 1);
            continue;
        }
        let bb = node_break_before(&snap.nodes[i]);
        let is_forced_break = bb == crate::snapshot::BREAK_PAGE
            || bb == crate::snapshot::BREAK_LEFT
            || bb == crate::snapshot::BREAK_RIGHT;
        if is_forced_break && max_shifted_bottom <= snap.nodes[i].y + 0.5 {
            break;
        }
        let dst_owner = owners[i];
        if let Some(cell_idx) = dst_owner {
            if dst_owner != src_owner && snap.nodes[cell_idx].y < pivot - 0.5 {
                // This rowspan cell starts above the moved content: grow its outer
                // box to stay aligned with the last row, and leave its independent
                // internal text flow untouched so sibling row shifts don't inject
                // spurious gaps between its paragraphs.
                if i == cell_idx && snap.nodes[i].y + snap.nodes[i].h > pivot + 0.5 {
                    snap.nodes[i].h += gap;
                }
                i += 1;
                continue;
            }
        }
        shift_node_y(&mut snap.nodes[i], gap);
        let n = &snap.nodes[i];
        max_shifted_bottom = max_shifted_bottom.max(n.y + n.h);
        for l in &n.lines {
            max_shifted_bottom = max_shifted_bottom.max(l.y + l.h);
        }
        i += 1;
    }
}

/// Reposition `position: absolute` subtrees so they follow their containing block's
/// accumulated vertical shift across page breaks.
fn reposition_out_of_flow_nodes(
    snap: &mut Snapshot,
    children: &[Vec<usize>],
    orig_y: &[f32],
    content_h_px: f32,
) {
    for i in 0..snap.nodes.len() {
        let pos_kind = snap.nodes[i]
            .ext
            .as_ref()
            .map(|e| e.position_kind)
            .unwrap_or(0);
        if pos_kind != crate::snapshot::POS_ABSOLUTE {
            continue;
        }
        let cb = snap.nodes[i]
            .ext
            .as_ref()
            .map(|e| e.containing_block)
            .unwrap_or(-1);
        let anchor_idx = if cb >= 0 && (cb as usize) < snap.nodes.len() {
            Some(cb as usize)
        } else if snap.nodes[i].parent >= 0 && (snap.nodes[i].parent as usize) < snap.nodes.len() {
            Some(snap.nodes[i].parent as usize)
        } else {
            None
        };
        if let Some(anc) = anchor_idx {
            let anc_delta = snap.nodes[anc].y - orig_y[anc];
            let own_delta = snap.nodes[i].y - orig_y[i];
            let adjust = anc_delta - own_delta;
            if adjust.abs() > 0.01 {
                shift_subtree(snap, children, i, adjust);
            }
            if content_h_px > 0.0 {
                let mut sub = Vec::new();
                collect_subtree(snap, children, i, &mut sub);
                for &s in sub.iter() {
                    for l in snap.nodes[s].lines.iter_mut() {
                        l.page = (l.y / content_h_px).floor().max(0.0) as u32;
                        l.draw_y = l.y;
                    }
                }
            }
        }
    }
}

/// Resolved per-page @page geometry and 16 margin boxes.
struct ResolvedPageStyle {
    width_pt: f32,
    height_pt: f32,
    margin_pt: [f32; 4], // top, right, bottom, left
    margin_boxes: Vec<crate::snapshot::MarginBoxSpec>,
}

fn resolve_page_style(snap: &Snapshot, page: u32, page_name_idx: Option<i16>) -> ResolvedPageStyle {
    let mut width_pt = snap.page_width_pt;
    let mut height_pt = snap.page_height_pt;
    let mut margin_pt = [
        snap.margin_top,
        snap.margin_right,
        snap.margin_bottom,
        snap.margin_left,
    ];
    let mut boxes: [Option<crate::snapshot::MarginBoxSpec>; 16] = std::array::from_fn(|_| None);

    let apply_rule = |rule: &crate::snapshot::PageRule,
                      width_pt: &mut f32,
                      height_pt: &mut f32,
                      margin_pt: &mut [f32; 4],
                      boxes: &mut [Option<crate::snapshot::MarginBoxSpec>; 16]| {
        if let Some((w, h)) = rule.size_pt {
            if w > 0.0 && h > 0.0 {
                *width_pt = w;
                *height_pt = h;
            }
        }
        if let Some(m) = rule.margin_pt {
            *margin_pt = m;
        }
        for mb in &rule.margin_boxes {
            if (mb.box_id as usize) < 16 {
                boxes[mb.box_id as usize] = Some(mb.clone());
            }
        }
    };

    // Priority order per CSS Paged Media L3: default -> :left/:right -> :first -> named page
    for r in &snap.config.page_rules {
        if r.selector_kind == 0 {
            apply_rule(r, &mut width_pt, &mut height_pt, &mut margin_pt, &mut boxes);
        }
    }
    let is_left = (page + 1) % 2 == 0;
    for r in &snap.config.page_rules {
        if (is_left && r.selector_kind == 2) || (!is_left && r.selector_kind == 3) {
            apply_rule(r, &mut width_pt, &mut height_pt, &mut margin_pt, &mut boxes);
        }
    }
    if page == 0 {
        for r in &snap.config.page_rules {
            if r.selector_kind == 1 {
                apply_rule(r, &mut width_pt, &mut height_pt, &mut margin_pt, &mut boxes);
            }
        }
    }
    if let Some(idx) = page_name_idx {
        if idx >= 0 && (idx as usize) < snap.config.page_rules.len() {
            apply_rule(
                &snap.config.page_rules[idx as usize],
                &mut width_pt,
                &mut height_pt,
                &mut margin_pt,
                &mut boxes,
            );
        }
    }

    ResolvedPageStyle {
        width_pt,
        height_pt,
        margin_pt,
        margin_boxes: boxes.into_iter().flatten().collect(),
    }
}

/// Draw CSS @page 16 margin boxes (outside the content clip) when explicit
/// `pageConfig` header/footer is not overriding them.
fn draw_margin_boxes(
    snap: &Snapshot,
    fontctx: &FontCtx,
    style: &ResolvedPageStyle,
    page: u32,
    total: u32,
    out: &mut String,
) {
    if style.margin_boxes.is_empty() {
        return;
    }
    // Explicit JS pageConfig takes precedence over CSS @page margin boxes.
    if snap.config.static_hf.is_some() || !snap.per_page_hf.is_empty() {
        return;
    }
    let pw = style.width_pt;
    let ph = style.height_pt;
    let [mt, mr, mb, ml] = style.margin_pt;
    let cw = (pw - ml - mr).max(0.0);
    let ch = (ph - mt - mb).max(0.0);

    for mbox in &style.margin_boxes {
        let (bx, by, bw, bh) = match mbox.box_id {
            0 => (0.0, ph - mt, ml, mt),                     // @top-left-corner
            1 => (ml, ph - mt, cw / 3.0, mt),                // @top-left
            2 => (ml + cw / 3.0, ph - mt, cw / 3.0, mt),     // @top-center
            3 => (ml + cw * 2.0 / 3.0, ph - mt, cw / 3.0, mt), // @top-right
            4 => (pw - mr, ph - mt, mr, mt),                 // @top-right-corner
            5 => (0.0, 0.0, ml, mb),                         // @bottom-left-corner
            6 => (ml, 0.0, cw / 3.0, mb),                    // @bottom-left
            7 => (ml + cw / 3.0, 0.0, cw / 3.0, mb),         // @bottom-center
            8 => (ml + cw * 2.0 / 3.0, 0.0, cw / 3.0, mb),   // @bottom-right
            9 => (pw - mr, 0.0, mr, mb),                     // @bottom-right-corner
            10 => (0.0, mb + ch * 2.0 / 3.0, ml, ch / 3.0),  // @left-top
            11 => (0.0, mb + ch / 3.0, ml, ch / 3.0),        // @left-middle
            12 => (0.0, mb, ml, ch / 3.0),                   // @left-bottom
            13 => (pw - mr, mb + ch * 2.0 / 3.0, mr, ch / 3.0), // @right-top
            14 => (pw - mr, mb + ch / 3.0, mr, ch / 3.0),    // @right-middle
            15 => (pw - mr, mb, mr, ch / 3.0),               // @right-bottom
            _ => continue,
        };
        if bw <= 0.1 || bh <= 0.1 {
            continue;
        }
        out.push_str("q\n");
        if let Some(bg) = mbox.bg {
            if bg[3] > 0.001 {
                out.push_str(&format!(
                    "{} {} {} rg {} {} {} {} re f\n",
                    f(bg[0]),
                    f(bg[1]),
                    f(bg[2]),
                    f(bx),
                    f(by),
                    f(bw),
                    f(bh)
                ));
            }
        }
        let text = resolve_placeholders(&mbox.content, page, total);
        if !text.is_empty() {
            let fs_pt = (mbox.font_size_px.max(6.0)) * PX_TO_PT;
            let color = mbox.color;
            out.push_str(&format!("{} {} {} rg\n", f(color[0]), f(color[1]), f(color[2])));
            let (latin_bytes, text_w_pt, cid_runs) = if let Some(cf) =
                select_cid_font(fontctx, &mbox.family, mbox.weight, mbox.italic, &text)
            {
                let primary_idx = (cf.key - 2) as usize;
                let runs = encode_cid_with_fallback(fontctx, primary_idx, mbox.weight, mbox.italic, &text, false);
                let total_1000: u32 = runs.iter().map(|r| r.width_1000).sum();
                let width = (total_1000 as f32 / 1000.0) * fs_pt;
                (Vec::new(), width, Some(runs))
            } else {
                let bytes = encode_winansi(&text);
                let width = (text_width_units(&bytes) as f32 / 1000.0) * fs_pt;
                (bytes, width, None)
            };
            let tx = match mbox.align {
                1 => bx + (bw - text_w_pt) * 0.5,
                2 => bx + bw - text_w_pt,
                _ => bx,
            };
            let ty = match mbox.valign {
                0 => by + bh - fs_pt,
                2 => by + fs_pt * 0.2,
                _ => by + (bh - fs_pt) * 0.5 + fs_pt * 0.2,
            };
            out.push_str("BT\n0 Tr\n");
            if let Some(runs) = &cid_runs {
                let mut pen = 0.0_f32;
                for run in runs {
                    let font_op = match run.kind {
                        EncodedFontKind::Cid(fi) => {
                            format!("/F{} {} Tf\n", fontctx.cid[fi].key, f(fs_pt))
                        }
                        EncodedFontKind::Latin => format!(
                            "{} {} Tf\n",
                            latin_font_token(&mbox.family, mbox.weight, mbox.italic),
                            f(fs_pt)
                        ),
                    };
                    out.push_str(&font_op);
                    out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(tx + pen), f(ty)));
                    out.push_str(&format!("<{}> Tj\n", hex(&run.bytes)));
                    pen += (run.width_1000 as f32 / 1000.0) * fs_pt;
                }
            } else {
                out.push_str(&format!(
                    "{} {} Tf\n",
                    latin_font_token(&mbox.family, mbox.weight, mbox.italic),
                    f(fs_pt)
                ));
                out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(tx), f(ty)));
                out.push_str(&format!("<{}> Tj\n", hex(&latin_bytes)));
            }
            out.push_str("ET\n");
        }
        out.push_str("Q\n");
    }
}

/// Return the effective break-before directive for a node.
fn node_break_before(node: &Node) -> u8 {
    if node.page_break {
        return crate::snapshot::BREAK_PAGE;
    }
    node.ext.as_ref().map(|e| e.break_before).unwrap_or(0)
}

/// Return the effective break-after directive for a node.
fn node_break_after(node: &Node) -> u8 {
    node.ext.as_ref().map(|e| e.break_after).unwrap_or(0)
}

/// Return whether a node is out-of-flow (position: absolute / fixed).
fn node_is_out_of_flow(node: &Node) -> bool {
    node.ext
        .as_ref()
        .map(|e| {
            e.position_kind == crate::snapshot::POS_ABSOLUTE
                || e.position_kind == crate::snapshot::POS_FIXED
        })
        .unwrap_or(false)
}

/// Compute vertical bounds `(min_y, max_y)` of a node and its entire subtree.
fn subtree_vertical_bounds(snap: &Snapshot, children: &[Vec<usize>], root: usize) -> (f32, f32) {
    let mut lo = snap.nodes[root].y;
    let mut hi = snap.nodes[root].y + snap.nodes[root].h;
    let mut sub = Vec::new();
    collect_subtree(snap, children, root, &mut sub);
    for &s in sub.iter() {
        let n = &snap.nodes[s];
        lo = lo.min(n.y);
        hi = hi.max(n.y + n.h);
        for l in n.lines.iter() {
            lo = lo.min(l.y);
            hi = hi.max(l.y + l.h);
        }
    }
    (lo, hi)
}

/// Find the index of the first in-flow node strictly after `root`'s subtree.
fn next_flow_node_after(snap: &Snapshot, children: &[Vec<usize>], root: usize) -> Option<usize> {
    let mut sub = Vec::new();
    collect_subtree(snap, children, root, &mut sub);
    let tail_start = sub.iter().copied().max().map(|v| v + 1).unwrap_or(root + 1);
    for idx in tail_start..snap.nodes.len() {
        let n = &snap.nodes[idx];
        if node_is_out_of_flow(n) {
            continue;
        }
        if n.h > 0.0 || !n.lines.is_empty() {
            return Some(idx);
        }
    }
    None
}

/// Resolve the effective `(orphans, widows)` for a node by walking ancestors.
/// Returns `None` when neither the node nor any ancestor carries explicit orphans/widows.
fn effective_orphans_widows(snap: &Snapshot, node_idx: usize) -> Option<(usize, usize)> {
    let mut cur = node_idx as i32;
    let mut guard = 0;
    while cur >= 0 && (cur as usize) < snap.nodes.len() && guard < 128 {
        let n = &snap.nodes[cur as usize];
        if let Some(ext) = &n.ext {
            if ext.orphans > 0 || ext.widows > 0 {
                let o = if ext.orphans > 0 { ext.orphans as usize } else { 2 };
                let w = if ext.widows > 0 { ext.widows as usize } else { 2 };
                return Some((o, w));
            }
        }
        cur = n.parent;
        guard += 1;
    }
    None
}

/// For `break-after: avoid` (keep-with-next), compute the bottom Y of the first
/// indivisible unit of `next_idx` (either the whole box if small / division_disable,
/// or the first `orphans` lines of its first text node).
fn first_keep_unit_bottom(snap: &Snapshot, children: &[Vec<usize>], next_idx: usize, content_h_px: f32) -> f32 {
    let next_node = &snap.nodes[next_idx];
    let (lo, hi) = subtree_vertical_bounds(snap, children, next_idx);
    if next_node.division_disable || (hi - lo) <= content_h_px * 0.25 {
        return hi;
    }
    let mut sub = Vec::new();
    collect_subtree(snap, children, next_idx, &mut sub);
    for &s in sub.iter() {
        let n = &snap.nodes[s];
        if n.kind == 1 && !n.lines.is_empty() {
            let (orphans, _) = effective_orphans_widows(snap, s).unwrap_or((2, 2));
            let take = orphans.min(n.lines.len()).max(1);
            let line = &n.lines[take - 1];
            return line.y + line.h;
        }
    }
    hi
}

/// Compute gap to advance `y` to the start of a new page satisfying `break_kind`
/// (`BREAK_PAGE`, `BREAK_LEFT`, `BREAK_RIGHT`).
fn break_gap_for_kind(y: f32, content_h_px: f32, break_kind: u8) -> f32 {
    if content_h_px <= 0.0 {
        return 0.0;
    }
    let page = (y / content_h_px).floor().max(0.0);
    let boundary = page * content_h_px;
    let on_boundary = (y - boundary).abs() <= 0.5;
    let mut target_page = if on_boundary { page as i64 } else { page as i64 + 1 };
    // 1-based page number: page 1 (idx 0) = right (odd), page 2 (idx 1) = left (even).
    match break_kind {
        crate::snapshot::BREAK_LEFT => {
            if (target_page + 1) % 2 != 0 {
                target_page += 1;
            }
        }
        crate::snapshot::BREAK_RIGHT => {
            if (target_page + 1) % 2 != 1 {
                target_page += 1;
            }
        }
        _ => {}
    }
    let target = target_page as f32 * content_h_px;
    let gap = target - y;
    if gap > 0.5 { gap } else { 0.0 }
}

/// Apply pageBreak / break-before / break-after / break-after: avoid / divisionDisable
/// by shifting subtrees in document space so geometric pagination naturally places them.
fn apply_break_directives(snap: &mut Snapshot, children: &[Vec<usize>], content_h_px: f32) -> bool {
    if content_h_px <= 0.0 {
        return false;
    }

    let mut any_moved = false;
    for _ in 0..24 {
        let mut moved = false;
        let mut last_page_name: Option<i16> = None;
        for i in 0..snap.nodes.len() {
            if node_is_out_of_flow(&snap.nodes[i]) {
                continue;
            }

            // 0. CSS @page named page change forces a page break before this node
            let cur_page_name = snap.nodes[i]
                .ext
                .as_ref()
                .map(|e| e.page_name_idx)
                .unwrap_or(-1);
            if cur_page_name >= 0 {
                if let Some(prev_name) = last_page_name {
                    if prev_name != cur_page_name {
                        let gap = break_gap_for_kind(
                            snap.nodes[i].y,
                            content_h_px,
                            crate::snapshot::BREAK_PAGE,
                        );
                        if gap > 0.5 {
                            shift_flow_tail(snap, children, i, gap);
                            moved = true;
                        }
                    }
                }
                last_page_name = Some(cur_page_name);
            }

            // 1. break-before (page / always / left / right) and legacy pageBreak
            let bb = node_break_before(&snap.nodes[i]);
            if bb == crate::snapshot::BREAK_PAGE
                || bb == crate::snapshot::BREAK_LEFT
                || bb == crate::snapshot::BREAK_RIGHT
            {
                let y = snap.nodes[i].y;
                let gap = break_gap_for_kind(y, content_h_px, bb);
                if gap > 0.5 {
                    shift_flow_tail(snap, children, i, gap);
                    moved = true;
                }
            }

            // 2. divisionDisable / break-inside: avoid
            let is_division_disable = {
                let n = &snap.nodes[i];
                n.division_disable && n.kind == 0
            };

            if is_division_disable {
                let (lo, hi) = subtree_vertical_bounds(snap, children, i);
                let top_page = (lo / content_h_px).floor();
                let bot_page = ((hi - 1e-3) / content_h_px).floor();
                if bot_page > top_page && (hi - lo) < content_h_px {
                    let target = (top_page + 1.0) * content_h_px;
                    let gap = target - lo;
                    if gap > 0.5 {
                        shift_flow_tail(snap, children, i, gap);
                        moved = true;
                    }
                }
            }

            // 3. break-after: avoid (keep-with-next, supports chained headings e.g. h2 + h3 + p)
            let ba = node_break_after(&snap.nodes[i]);
            if ba == crate::snapshot::BREAK_AVOID && snap.nodes[i].kind == 0 {
                let (lo, mut hi) = subtree_vertical_bounds(snap, children, i);
                let mut cur = i;
                let mut chain_guard = 0;
                while chain_guard < 16 {
                    if let Some(next_idx) = next_flow_node_after(snap, children, cur) {
                        let (_, next_hi) = subtree_vertical_bounds(snap, children, next_idx);
                        if node_break_after(&snap.nodes[next_idx]) == crate::snapshot::BREAK_AVOID
                        {
                            hi = hi.max(next_hi);
                            cur = next_idx;
                            chain_guard += 1;
                            continue;
                        } else {
                            let unit_hi =
                                first_keep_unit_bottom(snap, children, next_idx, content_h_px);
                            hi = hi.max(unit_hi);
                            break;
                        }
                    } else {
                        break;
                    }
                }
                let top_page = (lo / content_h_px).floor().max(0.0);
                let bot_page = ((hi - 1e-3) / content_h_px).floor().max(0.0);
                let already_at_top = (lo - top_page * content_h_px).abs() <= 0.5;
                if bot_page > top_page && !already_at_top && (hi - lo) < content_h_px {
                    let target = (top_page + 1.0) * content_h_px;
                    let gap = target - lo;
                    if gap > 0.5 {
                        shift_flow_tail(snap, children, i, gap);
                        moved = true;
                    }
                }
            }

            // 4. break-after: page / always / left / right
            if ba == crate::snapshot::BREAK_PAGE
                || ba == crate::snapshot::BREAK_LEFT
                || ba == crate::snapshot::BREAK_RIGHT
            {
                if let Some(next_idx) = next_flow_node_after(snap, children, i) {
                    let (_, cur_hi) = subtree_vertical_bounds(snap, children, i);
                    let next_y = snap.nodes[next_idx].y;
                    let cur_end_page = ((cur_hi - 1e-3) / content_h_px).floor().max(0.0) as i64;
                    let next_page = (next_y / content_h_px).floor().max(0.0) as i64;
                    let mut target_page = if next_page <= cur_end_page {
                        cur_end_page + 1
                    } else {
                        next_page
                    };
                    match ba {
                        crate::snapshot::BREAK_LEFT => {
                            if (target_page + 1) % 2 != 0 {
                                target_page += 1;
                            }
                        }
                        crate::snapshot::BREAK_RIGHT => {
                            if (target_page + 1) % 2 != 1 {
                                target_page += 1;
                            }
                        }
                        _ => {}
                    }
                    let target = target_page as f32 * content_h_px;
                    let gap = target - next_y;
                    if gap > 0.5 {
                        shift_flow_tail(snap, children, next_idx, gap);
                        moved = true;
                    }
                }
            }
        }
        if moved {
            any_moved = true;
        } else {
            break;
        }
    }
    any_moved
}

/// Geometry derived from config + page size.
struct Geo {
    content_h_px: f32,
    header_h_pt: f32,
    footer_h_pt: f32,
}

fn compute_geo(snap: &Snapshot) -> Geo {
    let header_h_pt = snap.config.header_h_px * PX_TO_PT;
    let footer_h_pt = snap.config.footer_h_px * PX_TO_PT;
    let content_h_pt =
        snap.page_height_pt - snap.margin_top - snap.margin_bottom - header_h_pt - footer_h_pt;
    let content_h_pt = if content_h_pt > 0.0 {
        content_h_pt
    } else {
        snap.page_height_pt - snap.margin_top - snap.margin_bottom
    };
    let content_h_px = content_h_pt / PX_TO_PT;
    Geo {
        content_h_px,
        header_h_pt,
        footer_h_pt,
    }
}

fn page_height_pt(snap: &Snapshot, media_h: Option<f32>) -> f32 {
    media_h.unwrap_or(snap.page_height_pt)
}

fn content_height_pt_for_page(snap: &Snapshot, geo: &Geo, media_h: Option<f32>) -> f32 {
    let page_h_pt = page_height_pt(snap, media_h);
    let content_h_pt = page_h_pt - snap.margin_top - snap.margin_bottom - geo.header_h_pt - geo.footer_h_pt;
    if content_h_pt > 0.0 {
        content_h_pt
    } else {
        (page_h_pt - snap.margin_top - snap.margin_bottom).max(0.0)
    }
}

fn content_height_px_for_page(snap: &Snapshot, geo: &Geo, media_h: Option<f32>) -> f32 {
    content_height_pt_for_page(snap, geo, media_h) / PX_TO_PT
}

struct RepeatingTable {
    table_idx: usize,
    thead_idx: Option<usize>,
    tfoot_idx: Option<usize>,
}

fn node_table_role(node: &Node) -> u8 {
    node.ext.as_ref().map(|e| e.table_role).unwrap_or(0)
}

fn node_table_flags(node: &Node) -> u8 {
    node.ext.as_ref().map(|e| e.table_flags).unwrap_or(0)
}

fn collect_repeating_tables(snap: &Snapshot, children: &[Vec<usize>]) -> Vec<RepeatingTable> {
    let global_thead = (snap.config.repeat_table_flags & crate::snapshot::REPEAT_TABLE_THEAD) != 0;
    let global_tfoot = (snap.config.repeat_table_flags & crate::snapshot::REPEAT_TABLE_TFOOT) != 0;
    let mut out = Vec::new();
    for (idx, node) in snap.nodes.iter().enumerate() {
        if node_table_role(node) != crate::snapshot::TABLE_ROLE_TABLE {
            continue;
        }
        let flags = node_table_flags(node);
        let want_thead = global_thead && (flags & crate::snapshot::TABLE_FLAG_DISABLE_THEAD) == 0;
        let want_tfoot = global_tfoot || (flags & crate::snapshot::TABLE_FLAG_ENABLE_TFOOT) != 0;
        if !want_thead && !want_tfoot {
            continue;
        }
        let mut thead_idx = None;
        let mut tfoot_idx = None;
        for &c in children[idx].iter() {
            match node_table_role(&snap.nodes[c]) {
                crate::snapshot::TABLE_ROLE_THEAD if want_thead && thead_idx.is_none() => {
                    thead_idx = Some(c);
                }
                crate::snapshot::TABLE_ROLE_TFOOT if want_tfoot && tfoot_idx.is_none() => {
                    tfoot_idx = Some(c);
                }
                _ => {}
            }
        }
        if thead_idx.is_some() || tfoot_idx.is_some() {
            out.push(RepeatingTable {
                table_idx: idx,
                thead_idx,
                tfoot_idx,
            });
        }
    }
    out
}

/// Reserve vertical space at the top of continuation pages for repeating `<thead>`
/// (and at the bottom of non-final pages for repeating `<tfoot>`) so repeated
/// headers/footers never overlap table body rows.
fn reserve_repeating_table_bands(snap: &mut Snapshot, children: &[Vec<usize>], content_h_px: f32) -> bool {
    if content_h_px <= 0.0 {
        return false;
    }
    let tables = collect_repeating_tables(snap, children);
    if tables.is_empty() {
        return false;
    }
    let mut any_moved = false;
    for tbl in &tables {
        let mut thead_sub = Vec::new();
        let (thead_page, thead_h) = if let Some(th) = tbl.thead_idx {
            collect_subtree(snap, children, th, &mut thead_sub);
            let (lo, hi) = subtree_vertical_bounds(snap, children, th);
            let h = hi - lo;
            if h > 0.5 && h < content_h_px * 0.5 {
                (((lo / content_h_px).floor().max(0.0)) as u32, h)
            } else {
                (0, 0.0)
            }
        } else {
            (0, 0.0)
        };

        let mut tfoot_sub = Vec::new();
        let tfoot_h = if let Some(tf) = tbl.tfoot_idx {
            collect_subtree(snap, children, tf, &mut tfoot_sub);
            let (lo, hi) = subtree_vertical_bounds(snap, children, tf);
            let h = hi - lo;
            if h > 0.5 && h < content_h_px * 0.4 {
                h
            } else {
                0.0
            }
        } else {
            0.0
        };

        if thead_h <= 0.0 && tfoot_h <= 0.0 {
            continue;
        }

        // Collect all body TRs (or direct non-thead/tfoot children) in document order.
        let mut all_sub = Vec::new();
        collect_subtree(snap, children, tbl.table_idx, &mut all_sub);
        let mut body_rows: Vec<usize> = Vec::new();
        for &n_idx in all_sub.iter() {
            if n_idx == tbl.table_idx || thead_sub.contains(&n_idx) || tfoot_sub.contains(&n_idx) {
                continue;
            }
            if node_table_role(&snap.nodes[n_idx]) == crate::snapshot::TABLE_ROLE_TR {
                body_rows.push(n_idx);
            }
        }
        if body_rows.is_empty() {
            continue;
        }

        // Determine the last page touched by body rows (used to avoid reserving tfoot on final page).
        let last_body_y = body_rows
            .iter()
            .map(|&r| subtree_vertical_bounds(snap, children, r).1)
            .fold(0.0_f32, f32::max);
        let last_body_page = ((last_body_y - 1e-3) / content_h_px).floor().max(0.0) as u32;

        for &row_idx in body_rows.iter() {
            let (row_lo, row_hi) = subtree_vertical_bounds(snap, children, row_idx);
            let row_page = (row_lo / content_h_px).floor().max(0.0) as u32;
            // Continuation page top reservation for thead
            if thead_h > 0.0 && row_page > thead_page {
                let safe_top = row_page as f32 * content_h_px + thead_h;
                if row_lo < safe_top - 0.5 {
                    let gap = safe_top - row_lo;
                    shift_flow_tail(snap, children, row_idx, gap);
                    any_moved = true;
                    continue;
                }
            }
            // Non-final page bottom reservation for tfoot
            if tfoot_h > 0.0 && row_page < last_body_page {
                let safe_bot = (row_page + 1) as f32 * content_h_px - tfoot_h;
                if row_hi > safe_bot + 0.5 && (row_hi - row_lo) < (content_h_px - thead_h - tfoot_h) {
                    let next_top = (row_page + 1) as f32 * content_h_px + thead_h;
                    let gap = next_top - row_lo;
                    if gap > 0.5 {
                        shift_flow_tail(snap, children, row_idx, gap);
                        any_moved = true;
                    }
                }
            }
        }

        // Also reserve continuation-page top space for flowing content inside
        // rowspan > 1 cells (whose internal text flow is decoupled from sibling
        // TR shifts so paragraphs aren't split by adjacent row boundaries).
        if thead_h > 0.0 {
            let span_cells: Vec<usize> = all_sub
                .iter()
                .copied()
                .filter(|&n_idx| {
                    n_idx != tbl.table_idx
                        && !thead_sub.contains(&n_idx)
                        && !tfoot_sub.contains(&n_idx)
                        && node_table_role(&snap.nodes[n_idx]) == crate::snapshot::TABLE_ROLE_SPAN_CELL
                })
                .collect();
            for cell_idx in span_cells {
                let mut cell_sub = Vec::new();
                collect_subtree(snap, children, cell_idx, &mut cell_sub);
                if cell_sub.len() <= 1 {
                    continue;
                }
                let cell_y = snap.nodes[cell_idx].y;
                let mut first_content_y = f32::INFINITY;
                for &d in &cell_sub[1..] {
                    let dn = &snap.nodes[d];
                    if !dn.lines.is_empty() {
                        for l in &dn.lines {
                            first_content_y = first_content_y.min(l.y);
                        }
                    } else if dn.kind == 2 {
                        first_content_y = first_content_y.min(dn.y);
                    }
                }
                if !first_content_y.is_finite() {
                    continue;
                }
                let raw_pad = first_content_y - cell_y;
                let pad_top = if (0.0..=24.0).contains(&raw_pad) {
                    raw_pad
                } else {
                    4.0
                };
                // Find the earliest continuation-page line/image overlapping the
                // repeated thead band and push that page's slice down together.
                let mut fix_target: Option<(f32, f32)> = None;
                for &d in &cell_sub[1..] {
                    let dn = &snap.nodes[d];
                    if !dn.lines.is_empty() {
                        for l in &dn.lines {
                            let p = (l.y / content_h_px).floor().max(0.0) as u32;
                            if p > thead_page {
                                let safe_top = p as f32 * content_h_px + thead_h + pad_top;
                                if l.y < safe_top - 0.5 {
                                    match fix_target {
                                        None => fix_target = Some((l.y, safe_top)),
                                        Some((ey, _)) if l.y < ey => fix_target = Some((l.y, safe_top)),
                                        _ => {}
                                    }
                                }
                            }
                        }
                    } else if dn.kind == 2 {
                        let p = (dn.y / content_h_px).floor().max(0.0) as u32;
                        if p > thead_page {
                            let safe_top = p as f32 * content_h_px + thead_h + pad_top;
                            if dn.y < safe_top - 0.5 {
                                match fix_target {
                                    None => fix_target = Some((dn.y, safe_top)),
                                    Some((ey, _)) if dn.y < ey => fix_target = Some((dn.y, safe_top)),
                                    _ => {}
                                }
                            }
                        }
                    }
                }
                if let Some((earliest_y, safe_top)) = fix_target {
                    let gap = safe_top - earliest_y;
                    if gap > 0.5 {
                        for &d in &cell_sub[1..] {
                            let dn = &mut snap.nodes[d];
                            if dn.y >= earliest_y - 0.5 {
                                shift_node_y(dn, gap);
                            } else if !dn.lines.is_empty() {
                                let mut moved = false;
                                for l in dn.lines.iter_mut() {
                                    if l.y >= earliest_y - 0.5 {
                                        l.y += gap;
                                        l.draw_y += gap;
                                        moved = true;
                                    }
                                }
                                if moved {
                                    dn.h += gap;
                                }
                            }
                        }
                        any_moved = true;
                    }
                }
            }
        }
    }
    any_moved
}

/// Temporarily shift a subtree (e.g. `<thead>` or `<tfoot>`) by `dy` so it renders
/// on `target_page`, invoke `draw_node`, then restore exact original coordinates.
#[allow(clippy::too_many_arguments)]
fn draw_subtree_cloned_on_page(
    snap: &mut Snapshot,
    fontctx: &FontCtx,
    geo: &Geo,
    children: &[Vec<usize>],
    page_buckets: &[Option<Vec<Vec<usize>>>],
    subtree_min_y: &mut [f32],
    subtree_max_y: &mut [f32],
    root: usize,
    target_page: u32,
    dy: f32,
    content_h_px: f32,
    page_h_pt: f32,
    content: &mut String,
    image_ids: &mut Vec<u32>,
) {
    let mut sub = Vec::new();
    collect_subtree(snap, children, root, &mut sub);
    let saved_nodes: Vec<(f32, Vec<(f32, f32, u32)>)> = sub
        .iter()
        .map(|&idx| {
            let n = &snap.nodes[idx];
            let lines = n.lines.iter().map(|l| (l.y, l.draw_y, l.page)).collect();
            (n.y, lines)
        })
        .collect();
    let saved_bounds: Vec<(f32, f32)> = sub
        .iter()
        .map(|&idx| (subtree_min_y[idx], subtree_max_y[idx]))
        .collect();

    for &idx in sub.iter() {
        let n = &mut snap.nodes[idx];
        n.y += dy;
        for l in n.lines.iter_mut() {
            l.y += dy;
            l.draw_y += dy;
            l.page = target_page;
        }
        subtree_min_y[idx] += dy;
        subtree_max_y[idx] += dy;
    }

    draw_node(
        snap,
        fontctx,
        geo,
        children,
        page_buckets,
        subtree_min_y,
        subtree_max_y,
        root,
        target_page,
        content_h_px,
        page_h_pt,
        content,
        image_ids,
    );

    for ((&idx, (orig_y, orig_lines)), (orig_min, orig_max)) in
        sub.iter().zip(saved_nodes.into_iter()).zip(saved_bounds.into_iter())
    {
        let n = &mut snap.nodes[idx];
        n.y = orig_y;
        for (l, (ly, ldy, lp)) in n.lines.iter_mut().zip(orig_lines.into_iter()) {
            l.y = ly;
            l.draw_y = ldy;
            l.page = lp;
        }
        subtree_min_y[idx] = orig_min;
        subtree_max_y[idx] = orig_max;
    }
}

/// Assign each text line to a page; return total page count. Shared by
/// count_pages and the render path so they stay consistent.
pub fn assign_pages(snap: &mut Snapshot) -> u32 {
    PRECISION.with(|p| p.set(snap.config.precision.max(1).min(4)));

    if snap.config.single_page {
        for node in snap.nodes.iter_mut() {
            for line in node.lines.iter_mut() {
                line.page = 0;
                line.draw_y = line.y;
            }
        }
        return 1;
    }

    let geo = compute_geo(snap);
    let children = build_children(snap);
    let orig_y: Vec<f32> = snap.nodes.iter().map(|n| n.y).collect();
    let content_h_px = geo.content_h_px;
    let span_owners = span_cell_owners(snap);

    // Run break directives, line snapping + orphans/widows, and repeating table
    // header reservations together until converged so shifts from an earlier
    // repeating <thead> still honor downstream orphans/widows and break-before.
    for _ in 0..16 {
        let breaks_moved = apply_break_directives(snap, &children, content_h_px);

        let mut lines_moved = false;
        for idx in 0..snap.nodes.len() {
            let ow = if snap.nodes[idx].kind == 1 && snap.nodes[idx].lines.len() >= 2 {
                effective_orphans_widows(snap, idx)
            } else {
                None
            };
            let src_owner = span_owners[idx];
            let (_, right) = snap.nodes.split_at_mut(idx);
            let (node, tail) = right.split_first_mut().unwrap();
            if node.kind != 1 {
                continue;
            }
            // Pass A: snap individual lines that straddle a page boundary.
            let snap_lines = |node: &mut Node, tail: &mut [Node]| -> bool {
                let mut shifted = false;
                for li in 0..node.lines.len() {
                    let top = node.lines[li].y;
                    let bottom = top + node.lines[li].h;
                    let mut page = (top / content_h_px).floor() as i64;
                    if page < 0 {
                        page = 0;
                    }
                    let band_bottom = (page + 1) as f32 * content_h_px;
                    if bottom > band_bottom && (bottom - top) < content_h_px {
                        let gap = band_bottom - top;
                        if gap > 0.0 {
                            // Preserve whitespace at the page break by inserting the gap
                            // into document flow instead of only snapping this one line.
                            shift_lines_from(node, li, gap);
                            let mut max_b = node.y + node.h;
                            for l in &node.lines {
                                max_b = max_b.max(l.y + l.h);
                            }
                            let mut straddling_cell: Option<usize> = None;
                            for (k, later) in tail.iter_mut().enumerate() {
                                if node_is_out_of_flow(later) {
                                    continue;
                                }
                                let later_idx = idx + 1 + k;
                                let dst_owner = span_owners[later_idx];
                                if let Some(cell_idx) = dst_owner {
                                    if dst_owner != src_owner {
                                        if later_idx == cell_idx {
                                            if later.y < top - 0.5 {
                                                straddling_cell = Some(cell_idx);
                                                if later.y + later.h > top + 0.5 {
                                                    later.h += gap;
                                                }
                                                continue;
                                            }
                                        } else if straddling_cell == Some(cell_idx) {
                                            continue;
                                        }
                                    }
                                } else if src_owner.is_some() && max_b <= later.y + 0.5 {
                                    break;
                                }
                                let bb = node_break_before(later);
                                if (bb == crate::snapshot::BREAK_PAGE
                                    || bb == crate::snapshot::BREAK_LEFT
                                    || bb == crate::snapshot::BREAK_RIGHT)
                                    && max_b <= later.y + 0.5
                                {
                                    break;
                                }
                                shift_node_y(later, gap);
                                max_b = max_b.max(later.y + later.h);
                            }
                            shifted = true;
                        }
                        let moved_top = node.lines[li].y;
                        page = (moved_top / content_h_px).floor() as i64;
                        if page < 0 {
                            page = 0;
                        }
                        node.lines[li].draw_y = moved_top;
                    } else {
                        node.lines[li].draw_y = top;
                    }
                    if page < 0 {
                        page = 0;
                    }
                    node.lines[li].page = page as u32;
                }
                shifted
            };

            if snap_lines(node, tail) {
                lines_moved = true;
            }

            // Pass B: enforce CSS orphans & widows across page breaks within this text node.
            if let Some((orphans, widows)) = ow {
                for _ in 0..8 {
                    let mut adjusted = false;
                    let n = node.lines.len();
                    let mut split_at = None;
                    for li in 1..n {
                        if node.lines[li].page > node.lines[li - 1].page {
                            let p_before = node.lines[li - 1].page;
                            let p_after = node.lines[li].page;
                            let first_on_before = (0..li)
                                .rev()
                                .take_while(|&k| node.lines[k].page == p_before)
                                .last()
                                .unwrap_or(0);
                            let head_count = li - first_on_before;
                            let tail_count = (li..n)
                                .take_while(|&k| node.lines[k].page == p_after)
                                .count();

                            let first_top = node.lines[first_on_before].y;
                            let at_page_top =
                                (first_top - p_before as f32 * content_h_px).abs() <= 0.5;

                            if head_count < orphans && !at_page_top {
                                split_at = Some((first_on_before, p_before + 1));
                                break;
                            } else if tail_count < widows {
                                let need = widows - tail_count;
                                if head_count >= orphans + need {
                                    split_at = Some((li - need, p_before + 1));
                                    break;
                                } else if !at_page_top {
                                    split_at = Some((first_on_before, p_before + 1));
                                    break;
                                }
                            }
                        }
                    }
                    if let Some((push_idx, target_page)) = split_at {
                        let target_y = target_page as f32 * content_h_px;
                        let gap = target_y - node.lines[push_idx].y;
                        if gap > 0.5 {
                            let pivot = node.lines[push_idx].y;
                            shift_lines_from(node, push_idx, gap);
                            let mut max_b = node.y + node.h;
                            for l in &node.lines {
                                max_b = max_b.max(l.y + l.h);
                            }
                            let mut straddling_cell: Option<usize> = None;
                            for (k, later) in tail.iter_mut().enumerate() {
                                if node_is_out_of_flow(later) {
                                    continue;
                                }
                                let later_idx = idx + 1 + k;
                                let dst_owner = span_owners[later_idx];
                                if let Some(cell_idx) = dst_owner {
                                    if dst_owner != src_owner {
                                        if later_idx == cell_idx {
                                            if later.y < pivot - 0.5 {
                                                straddling_cell = Some(cell_idx);
                                                if later.y + later.h > pivot + 0.5 {
                                                    later.h += gap;
                                                }
                                                continue;
                                            }
                                        } else if straddling_cell == Some(cell_idx) {
                                            continue;
                                        }
                                    }
                                } else if src_owner.is_some() && max_b <= later.y + 0.5 {
                                    break;
                                }
                                let bb = node_break_before(later);
                                if (bb == crate::snapshot::BREAK_PAGE
                                    || bb == crate::snapshot::BREAK_LEFT
                                    || bb == crate::snapshot::BREAK_RIGHT)
                                    && max_b <= later.y + 0.5
                                {
                                    break;
                                }
                                shift_node_y(later, gap);
                                max_b = max_b.max(later.y + later.h);
                            }
                            snap_lines(node, tail);
                            adjusted = true;
                            lines_moved = true;
                        }
                    }
                    if !adjusted {
                        break;
                    }
                }
            }
        }

        expand_box_heights_to_fit_children(snap, &children);
        let tables_moved = reserve_repeating_table_bands(snap, &children, content_h_px);
        if !breaks_moved && !lines_moved && !tables_moved {
            break;
        }
    }

    reposition_out_of_flow_nodes(snap, &children, &orig_y, content_h_px);

    let mut max_page: u32 = 0;
    for node in snap.nodes.iter() {
        let bottom = node.y + node.h;
        let p = ((bottom - 1e-3) / content_h_px).floor() as i64;
        if p > max_page as i64 {
            max_page = p as u32;
        }
        for line in node.lines.iter() {
            if line.page > max_page {
                max_page = line.page;
            }
        }
    }
    max_page + 1
}

pub fn paginate(
    snap: &mut Snapshot,
) -> Result<(Vec<PagePlan>, u32, FontCtx, Option<f32>), String> {
    DEBUG_LOG.with(|d| d.borrow_mut().clear());
    let total = assign_pages(snap);
    let fontctx = FontCtx::build(&snap.fonts)?;
    collect_used_cid_gids(snap, &fontctx, total);
    let geo = compute_geo(snap);

    let children = build_children(snap);
    let roots: Vec<usize> = snap
        .nodes
        .iter()
        .enumerate()
        .filter(|(_, n)| n.parent < 0)
        .map(|(i, _)| i)
        .collect();
    let mut subtree_min_y = vec![0.0_f32; snap.nodes.len()];
    let mut subtree_max_y = vec![0.0_f32; snap.nodes.len()];
    for &r in roots.iter() {
        compute_subtree_bounds(snap, &children, r, &mut subtree_min_y, &mut subtree_max_y);
    }

    // Single-page MediaBox height = content + bands + margins.
    // When the selected root itself clips overflow (e.g. a scroll viewport),
    // descendants may extend far beyond the visible region but must not enlarge
    // the PDF page; use the clipped root bounds in that case.
    let single_media_h = if snap.config.single_page {
        let clipped_root_bottom = roots
            .iter()
            .filter_map(|&idx| {
                let node = &snap.nodes[idx];
                if node.overflow_hidden {
                    Some(node.y + node.h)
                } else {
                    None
                }
            })
            .fold(0.0_f32, f32::max);
        let max_bottom = if clipped_root_bottom > 0.0 {
            clipped_root_bottom
        } else {
            snap.nodes
                .iter()
                .map(|n| n.y + n.h)
                .fold(0.0_f32, f32::max)
        };
        Some(
            snap.margin_top + geo.header_h_pt + max_bottom * PX_TO_PT + geo.footer_h_pt
                + snap.margin_bottom,
        )
    } else {
        None
    };

    let link_nodes: Vec<usize> = snap
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(idx, node)| {
            let href = node.href.as_ref()?;
            if href.is_empty() || node.w <= 0.0 || node.h <= 0.0 || node.render_mode == 2 {
                None
            } else {
                Some(idx)
            }
        })
        .collect();

    // For large containers (e.g. a root with 10,000 <section> children), bucket
    // children by overlapped page range so each page only visits its own slice.
    let mut page_buckets: Vec<Option<Vec<Vec<usize>>>> = vec![None; snap.nodes.len()];
    if total > 1 && single_media_h.is_none() {
        let ch_px = geo.content_h_px.max(1e-3);
        let max_p = (total - 1) as usize;
        for (idx, kids) in children.iter().enumerate() {
            if kids.len() <= 16 {
                continue;
            }
            let mut buckets = vec![Vec::new(); total as usize];
            for &c in kids.iter() {
                let min_y = subtree_min_y[c];
                let max_y = subtree_max_y[c];
                if max_y <= min_y {
                    continue;
                }
                let p0 = ((min_y / ch_px).floor() as isize).clamp(0, max_p as isize) as usize;
                let p1 = (((max_y - 1e-4) / ch_px).floor() as isize).clamp(0, max_p as isize) as usize;
                if p1 < p0 {
                    continue;
                }
                for p in p0..=p1 {
                    buckets[p].push(c);
                }
            }
            page_buckets[idx] = Some(buckets);
        }
    }

    let repeating_tables = if total > 1 && single_media_h.is_none() {
        collect_repeating_tables(snap, &children)
    } else {
        Vec::new()
    };

    // Collect multi-page rowspan cells so short merged-cell labels (e.g. "1",
    // "CARTON") can repeat cleanly on continuation pages whose slice would
    // otherwise be blank.
    let multi_page_span_cells: Vec<(usize, Option<usize>)> =
        if total > 1 && single_media_h.is_none() && geo.content_h_px > 0.0 {
            let ch = geo.content_h_px;
            snap.nodes
                .iter()
                .enumerate()
                .filter_map(|(idx, n)| {
                    if node_table_role(n) != crate::snapshot::TABLE_ROLE_SPAN_CELL
                        || children[idx].is_empty()
                    {
                        return None;
                    }
                    let p0 = (n.y / ch).floor().max(0.0) as u32;
                    let p1 = (((n.y + n.h) - 1e-3) / ch).floor().max(0.0) as u32;
                    if p1 <= p0 {
                        return None;
                    }
                    let mut cur = n.parent;
                    let mut tbl_opt = None;
                    let mut guard = 0;
                    while cur >= 0 && (cur as usize) < snap.nodes.len() && guard < 32 {
                        let ci = cur as usize;
                        if node_table_role(&snap.nodes[ci]) == crate::snapshot::TABLE_ROLE_TABLE {
                            tbl_opt = Some(ci);
                            break;
                        }
                        cur = snap.nodes[ci].parent;
                        guard += 1;
                    }
                    Some((idx, tbl_opt))
                })
                .collect()
        } else {
            Vec::new()
        };

    // Determine named @page index per page from nodes occupying each page.
    let mut page_name_for_page: Vec<Option<i16>> = vec![None; total as usize];
    if !snap.config.page_rules.is_empty() && geo.content_h_px > 0.0 {
        for n in snap.nodes.iter() {
            if let Some(ext) = &n.ext {
                if ext.page_name_idx >= 0 {
                    let p = (n.y / geo.content_h_px).floor().max(0.0) as usize;
                    if p < page_name_for_page.len() && page_name_for_page[p].is_none() {
                        page_name_for_page[p] = Some(ext.page_name_idx);
                    }
                }
            }
        }
    }

    // Collect top-level position: fixed nodes for per-page overlay rendering.
    let fixed_nodes: Vec<usize> = snap
        .nodes
        .iter()
        .enumerate()
        .filter_map(|(idx, n)| {
            let is_fixed = n
                .ext
                .as_ref()
                .map(|e| e.position_kind == crate::snapshot::POS_FIXED)
                .unwrap_or(false);
            if is_fixed { Some(idx) } else { None }
        })
        .collect();

    let mut pages = Vec::with_capacity(total as usize);
    for i in 0..total {
        CURRENT_PAGE_LEAVES.with(|l| l.borrow_mut().clear());
        let mut content = String::new();
        let resolved_style = if !snap.config.page_rules.is_empty() && single_media_h.is_none() {
            Some(resolve_page_style(snap, i, page_name_for_page[i as usize]))
        } else {
            None
        };
        let page_w_pt = resolved_style
            .as_ref()
            .map(|s| s.width_pt)
            .unwrap_or(snap.page_width_pt);
        let page_h_pt = resolved_style
            .as_ref()
            .map(|s| s.height_pt)
            .unwrap_or_else(|| page_height_pt(snap, single_media_h));
        let page_media_w = resolved_style.as_ref().map(|s| s.width_pt);
        let page_media_h = resolved_style
            .as_ref()
            .map(|s| s.height_pt)
            .or(single_media_h);
        let current_content_h_pt = content_height_pt_for_page(snap, &geo, page_media_h);
        // Always slice document space using the pagination stride (single_media_h
        // for single-page mode, otherwise geo.content_h_px) so a named @page with
        // a different physical height (e.g. landscape after portrait) still reads
        // the exact document band assigned by assign_pages().
        let slice_h_px = content_height_px_for_page(snap, &geo, single_media_h);
        let cx = snap.margin_left;
        let cy = snap.margin_bottom + geo.footer_h_pt;
        let cw = page_w_pt - snap.margin_left - snap.margin_right;
        let ch = current_content_h_pt;
        content.push_str("q\n");
        // background fill (within page media box, full page)
        if let Some(bg) = snap.config.background {
            if bg[3] > 0.001 {
                content.push_str(&format!(
                    "{} {} {} rg 0 0 {} {} re f\n",
                    f(bg[0]),
                    f(bg[1]),
                    f(bg[2]),
                    f(page_w_pt),
                    f(page_h_pt)
                ));
            }
        }
        let mut image_ids: Vec<u32> = Vec::new();
        draw_watermark(snap, &fontctx, i, total, page_h_pt, 0, &mut content, &mut image_ids);
        content.push_str(&format!(
            "{} {} {} {} re W n\n",
            f(cx),
            f(cy),
            f(cw),
            f(ch)
        ));
        // Compute per-page clipped slice bounds for multi-page rowspan cells so
        // their vertical borders stop cleanly flush with the last TR on each
        // page (with a closing bottom/top border) instead of overhanging into
        // the bottom margin gap.
        SPAN_CELL_SLICE.with(|m| m.borrow_mut().clear());
        if !multi_page_span_cells.is_empty() && slice_h_px > 0.0 {
            let band_top = i as f32 * slice_h_px;
            let band_bottom = band_top + slice_h_px;
            SPAN_CELL_SLICE.with(|m| {
                let mut map = m.borrow_mut();
                for &(cell_idx, tbl_opt) in &multi_page_span_cells {
                    let cell = &snap.nodes[cell_idx];
                    let cell_y = cell.y;
                    let cell_bot = cell_y + cell.h;
                    if cell_bot <= band_top + 0.5 || cell_y >= band_bottom - 0.5 {
                        continue;
                    }
                    let mut active_thead_h = 0.0_f32;
                    let mut active_tfoot_h = 0.0_f32;
                    if let Some(tbl_idx) = tbl_opt {
                        if let Some(rt) = repeating_tables.iter().find(|t| t.table_idx == tbl_idx) {
                            if let Some(th) = rt.thead_idx {
                                let th_min = subtree_min_y[th];
                                let th_h = subtree_max_y[th] - th_min;
                                let th_page = (th_min / slice_h_px).floor().max(0.0) as u32;
                                if i > th_page && th_h > 0.5 && th_h < slice_h_px * 0.5 {
                                    active_thead_h = th_h;
                                }
                            }
                            if let Some(tf) = rt.tfoot_idx {
                                let tf_min = subtree_min_y[tf];
                                let tf_h = subtree_max_y[tf] - tf_min;
                                let tf_page = (tf_min / slice_h_px).floor().max(0.0) as u32;
                                if i < tf_page && tf_h > 0.5 && tf_h < slice_h_px * 0.4 {
                                    active_tfoot_h = tf_h;
                                }
                            }
                        }
                    }
                    let mut rows_min_y = f32::INFINITY;
                    let mut rows_max_y = f32::NEG_INFINITY;
                    if cell.parent >= 0 && (cell.parent as usize) < children.len() {
                        for &sib in &children[cell.parent as usize] {
                            let sn = &snap.nodes[sib];
                            if node_table_role(sn) != crate::snapshot::TABLE_ROLE_TR {
                                continue;
                            }
                            let tr_top = sn.y;
                            let tr_bot = sn.y + sn.h;
                            if tr_top >= cell_y - 0.5
                                && tr_bot <= cell_bot + 0.5
                                && tr_top >= band_top - 0.5
                                && tr_top < band_bottom - 0.5
                            {
                                rows_min_y = rows_min_y.min(tr_top);
                                rows_max_y = rows_max_y.max(tr_bot.min(band_bottom));
                            }
                        }
                    }
                    let mut content_bot_on_page = f32::NEG_INFINITY;
                    let mut cell_sub = Vec::new();
                    collect_subtree(snap, &children, cell_idx, &mut cell_sub);
                    for &d in &cell_sub[1..] {
                        let dn = &snap.nodes[d];
                        for l in &dn.lines {
                            if l.page == i {
                                content_bot_on_page = content_bot_on_page.max(l.y + l.h);
                            }
                        }
                        if dn.kind == 2 && dn.y + dn.h > band_top + 0.5 && dn.y < band_bottom - 0.5 {
                            content_bot_on_page = content_bot_on_page.max(dn.y + dn.h);
                        }
                    }
                    let slice_top = if cell_y >= band_top - 0.5 {
                        cell_y
                    } else if rows_min_y.is_finite() {
                        rows_min_y.max(band_top + active_thead_h)
                    } else {
                        band_top + active_thead_h
                    };
                    let slice_bot = if cell_bot <= band_bottom + 0.5 {
                        cell_bot
                    } else if rows_max_y.is_finite() {
                        let b = if content_bot_on_page.is_finite() {
                            rows_max_y.max(content_bot_on_page + 2.0)
                        } else {
                            rows_max_y
                        };
                        b.min(band_bottom - active_tfoot_h)
                    } else {
                        band_bottom - active_tfoot_h
                    };
                    if slice_bot > slice_top + 0.5 {
                        map.insert(cell.id, (slice_top, slice_bot));
                    }
                }
            });
        }

        for &r in roots.iter() {
            draw_node(
                snap,
                &fontctx,
                &geo,
                &children,
                &page_buckets,
                &subtree_min_y,
                &subtree_max_y,
                r,
                i,
                slice_h_px,
                page_h_pt,
                &mut content,
                &mut image_ids,
            );
        }

        // Draw repeating <thead> / <tfoot> overlays on continuation pages.
        if !repeating_tables.is_empty() && slice_h_px > 0.0 {
            let band_top = i as f32 * slice_h_px;
            let band_bottom = band_top + slice_h_px;
            for tbl in &repeating_tables {
                let tbl_min = subtree_min_y[tbl.table_idx];
                let tbl_max = subtree_max_y[tbl.table_idx];
                if tbl_max <= band_top + 0.5 || tbl_min >= band_bottom - 0.5 {
                    continue;
                }
                if let Some(th) = tbl.thead_idx {
                    let th_min = subtree_min_y[th];
                    let th_max = subtree_max_y[th];
                    let th_h = th_max - th_min;
                    let th_page = (th_min / slice_h_px).floor().max(0.0) as u32;
                    if i > th_page && th_h > 0.5 && th_h < slice_h_px * 0.5 {
                        let dy = band_top - th_min;
                        draw_subtree_cloned_on_page(
                            snap,
                            &fontctx,
                            &geo,
                            &children,
                            &page_buckets,
                            &mut subtree_min_y,
                            &mut subtree_max_y,
                            th,
                            i,
                            dy,
                            slice_h_px,
                            page_h_pt,
                            &mut content,
                            &mut image_ids,
                        );
                    }
                }
                if let Some(tf) = tbl.tfoot_idx {
                    let tf_min = subtree_min_y[tf];
                    let tf_max = subtree_max_y[tf];
                    let tf_h = tf_max - tf_min;
                    let tf_page = (tf_min / slice_h_px).floor().max(0.0) as u32;
                    if i < tf_page && tf_h > 0.5 && tf_h < slice_h_px * 0.4 {
                        let dy = (band_bottom - tf_h) - tf_min;
                        draw_subtree_cloned_on_page(
                            snap,
                            &fontctx,
                            &geo,
                            &children,
                            &page_buckets,
                            &mut subtree_min_y,
                            &mut subtree_max_y,
                            tf,
                            i,
                            dy,
                            slice_h_px,
                            page_h_pt,
                            &mut content,
                            &mut image_ids,
                        );
                    }
                }
            }
        }

        // Repeat short/non-overflowing rowspan cell content on continuation-page
        // slices that would otherwise render empty (while leaving cells that
        // already have flowing content on page `i` untouched).
        if !multi_page_span_cells.is_empty() && slice_h_px > 0.0 {
            let band_top = i as f32 * slice_h_px;
            let band_bottom = band_top + slice_h_px;
            for &(cell_idx, tbl_opt) in &multi_page_span_cells {
                let cell_y = snap.nodes[cell_idx].y;
                let cell_h = snap.nodes[cell_idx].h;
                let cell_bot = cell_y + cell_h;
                if cell_bot <= band_top + 0.5 || cell_y >= band_bottom - 0.5 {
                    continue;
                }
                let mut cell_sub = Vec::new();
                collect_subtree(snap, &children, cell_idx, &mut cell_sub);
                let mut has_content_on_page = false;
                let mut content_min_y = f32::INFINITY;
                let mut content_max_y = f32::NEG_INFINITY;
                for &d in &cell_sub[1..] {
                    let dn = &snap.nodes[d];
                    if !dn.lines.is_empty() {
                        for l in &dn.lines {
                            content_min_y = content_min_y.min(l.y);
                            content_max_y = content_max_y.max(l.y + l.h);
                            if l.page == i {
                                has_content_on_page = true;
                            }
                        }
                    } else if dn.kind == 2 {
                        content_min_y = content_min_y.min(dn.y);
                        content_max_y = content_max_y.max(dn.y + dn.h);
                        if dn.y + dn.h > band_top + 0.5 && dn.y < band_bottom - 0.5 {
                            has_content_on_page = true;
                        }
                    }
                }
                if has_content_on_page
                    || !content_min_y.is_finite()
                    || content_max_y <= content_min_y
                {
                    continue;
                }
                let mut active_thead_h = 0.0_f32;
                let mut active_tfoot_h = 0.0_f32;
                if let Some(tbl_idx) = tbl_opt {
                    if let Some(rt) = repeating_tables.iter().find(|t| t.table_idx == tbl_idx) {
                        if let Some(th) = rt.thead_idx {
                            let th_min = subtree_min_y[th];
                            let th_h = subtree_max_y[th] - th_min;
                            let th_page = (th_min / slice_h_px).floor().max(0.0) as u32;
                            if i > th_page && th_h > 0.5 && th_h < slice_h_px * 0.5 {
                                active_thead_h = th_h;
                            }
                        }
                        if let Some(tf) = rt.tfoot_idx {
                            let tf_min = subtree_min_y[tf];
                            let tf_h = subtree_max_y[tf] - tf_min;
                            let tf_page = (tf_min / slice_h_px).floor().max(0.0) as u32;
                            if i < tf_page && tf_h > 0.5 && tf_h < slice_h_px * 0.4 {
                                active_tfoot_h = tf_h;
                            }
                        }
                    }
                }
                let (slice_top, slice_bot) = SPAN_CELL_SLICE
                    .with(|m| m.borrow().get(&snap.nodes[cell_idx].id).copied())
                    .unwrap_or((
                        cell_y.max(band_top + active_thead_h),
                        cell_bot.min(band_bottom - active_tfoot_h),
                    ));
                let slice_h = slice_bot - slice_top;
                let content_h = content_max_y - content_min_y;
                if slice_h < content_h + 4.0 {
                    continue;
                }
                let raw_top_offset = content_min_y - cell_y;
                let target_top = if raw_top_offset >= 0.0
                    && raw_top_offset <= 32.0
                    && raw_top_offset <= (cell_h - content_h) * 0.25
                {
                    slice_top + raw_top_offset
                } else {
                    slice_top + (slice_h - content_h) * 0.5
                };
                let dy = target_top - content_min_y;
                for &c in children[cell_idx].iter() {
                    draw_subtree_cloned_on_page(
                        snap,
                        &fontctx,
                        &geo,
                        &children,
                        &page_buckets,
                        &mut subtree_min_y,
                        &mut subtree_max_y,
                        c,
                        i,
                        dy,
                        slice_h_px,
                        page_h_pt,
                        &mut content,
                        &mut image_ids,
                    );
                }
            }
        }

        SPAN_CELL_SLICE.with(|m| m.borrow_mut().clear());

        // Draw position: fixed elements according to fixed_element_mode.
        if !fixed_nodes.is_empty()
            && snap.config.fixed_element_mode != crate::snapshot::FIXED_MODE_IGNORE
        {
            let should_draw_fixed =
                snap.config.fixed_element_mode == crate::snapshot::FIXED_MODE_REPEAT || i == 0;
            if should_draw_fixed {
                let dy = i as f32 * slice_h_px;
                IN_FIXED_OVERLAY.with(|c| c.set(true));
                for &fidx in &fixed_nodes {
                    draw_subtree_cloned_on_page(
                        snap,
                        &fontctx,
                        &geo,
                        &children,
                        &page_buckets,
                        &mut subtree_min_y,
                        &mut subtree_max_y,
                        fidx,
                        i,
                        dy,
                        slice_h_px,
                        page_h_pt,
                        &mut content,
                        &mut image_ids,
                    );
                }
                IN_FIXED_OVERLAY.with(|c| c.set(false));
            }
        }

        content.push_str("Q\n");

        // Header / footer or CSS @page 16 margin boxes (drawn outside the content clip).
        if snap.config.tagged {
            content.push_str("/Artifact BMC\n");
        }
        draw_header_footer(snap, &fontctx, i, total, &geo, page_h_pt, &mut content);
        if let Some(style) = &resolved_style {
            draw_margin_boxes(snap, &fontctx, style, i, total, &mut content);
        }
        draw_watermark(snap, &fontctx, i, total, page_h_pt, 1, &mut content, &mut image_ids);
        if snap.config.tagged {
            content.push_str("EMC\n");
        }

        let marked_leaves = CURRENT_PAGE_LEAVES.with(|l| std::mem::take(&mut *l.borrow_mut()));
        pages.push(PagePlan {
            content,
            image_ids,
            links: collect_page_links(snap, &geo, &link_nodes, i, slice_h_px, page_h_pt),
            media_w: page_media_w,
            media_h: page_media_h,
            marked_leaves,
        });
    }
    Ok((pages, total, fontctx, single_media_h))
}

