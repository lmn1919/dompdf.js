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
}

pub const PX_TO_PT: f32 = 0.75;
const ASCENT: f32 = 0.8; // approx Helvetica ascent / em, for baseline placement
const BORDER_SOLID: u8 = 0;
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
    if style == 1 {
        let on = (width_pt * 3.0).max(1.0);
        let off = (width_pt * 2.0).max(1.0);
        Some((on, off))
    } else {
        None
    }
}

fn set_dash(out: &mut String, style: u8, width_pt: f32) {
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
                            for later in tail.iter_mut() {
                                if node_is_out_of_flow(later) {
                                    continue;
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
                            shift_lines_from(node, push_idx, gap);
                            let mut max_b = node.y + node.h;
                            for l in &node.lines {
                                max_b = max_b.max(l.y + l.h);
                            }
                            for later in tail.iter_mut() {
                                if node_is_out_of_flow(later) {
                                    continue;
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

fn rect_pt(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32) -> (f32, f32, f32, f32) {
    let x0 = snap.margin_left + node.x * PX_TO_PT;
    let top_pt = page_h_pt - snap.margin_top - geo.header_h_pt
        - (node.y - page as f32 * content_h_px) * PX_TO_PT;
    let w = node.w * PX_TO_PT;
    let h = node.h * PX_TO_PT;
    let bottom = top_pt - h;
    (x0, bottom, w, h)
}

#[derive(Clone, Copy)]
struct BoxFragment {
    x0: f32,
    bottom: f32,
    w: f32,
    h: f32,
    first: bool,
    last: bool,
}

fn box_fragment_pt(
    snap: &Snapshot,
    geo: &Geo,
    node: &Node,
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
) -> Option<BoxFragment> {
    let band_top = page as f32 * content_h_px;
    let band_bottom = (page + 1) as f32 * content_h_px;
    let frag_top_px = node.y.max(band_top);
    let frag_bottom_px = (node.y + node.h).min(band_bottom);
    if frag_bottom_px <= frag_top_px + 1e-3 {
        return None;
    }
    let x0 = snap.margin_left + node.x * PX_TO_PT;
    let top_pt = page_h_pt - snap.margin_top - geo.header_h_pt - (frag_top_px - band_top) * PX_TO_PT;
    let w = node.w * PX_TO_PT;
    let h = (frag_bottom_px - frag_top_px) * PX_TO_PT;
    Some(BoxFragment {
        x0,
        bottom: top_pt - h,
        w,
        h,
        first: frag_top_px <= node.y + 1e-3,
        last: frag_bottom_px >= node.y + node.h - 1e-3,
    })
}

fn fragment_radii_pt(node: &Node, w: f32, h: f32, first: bool, last: bool) -> Option<[f32; 4]> {
    let mut radii = rounded_rect_radii_pt(node, w, h)?;
    if !first {
        radii[0] = 0.0;
        radii[1] = 0.0;
    }
    if !last {
        radii[2] = 0.0;
        radii[3] = 0.0;
    }
    if radii.iter().all(|r| *r <= 0.0) {
        None
    } else {
        Some(radii)
    }
}

fn collect_page_links(
    snap: &Snapshot,
    geo: &Geo,
    link_nodes: &[usize],
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
) -> Vec<LinkAnnotation> {
    if link_nodes.is_empty() {
        return Vec::new();
    }
    let band_top = page as f32 * content_h_px;
    let band_bottom = band_top + content_h_px;
    let content_left = snap.margin_left;
    let content_right = snap.page_width_pt - snap.margin_right;
    let mut links = Vec::new();

    for &idx in link_nodes.iter() {
        let node = &snap.nodes[idx];
        let Some(href) = node.href.as_ref() else { continue };
        let top_px = node.y.max(band_top);
        let bottom_px = (node.y + node.h).min(band_bottom);
        if bottom_px <= top_px {
            continue;
        }

        let x0 = (snap.margin_left + node.x * PX_TO_PT).max(content_left);
        let x1 = (snap.margin_left + (node.x + node.w) * PX_TO_PT).min(content_right);
        if x1 <= x0 {
            continue;
        }
        let top = page_h_pt - snap.margin_top - geo.header_h_pt
            - (top_px - band_top) * PX_TO_PT;
        let bottom = page_h_pt - snap.margin_top - geo.header_h_pt
            - (bottom_px - band_top) * PX_TO_PT;
        links.push(LinkAnnotation {
            href: href.clone(),
            rect: [x0, bottom, x1, top],
        });
    }
    links
}

fn find_image<'a>(snap: &'a Snapshot, image_id: u32) -> Option<&'a Image> {
    snap.images.iter().find(|img| img.id == image_id)
}

fn image_draw_rect_pt(node: &Node, img: &Image, box_x: f32, box_bottom: f32, box_w: f32, box_h: f32) -> (f32, f32, f32, f32) {
    let natural_w = (img.width as f32).max(1.0) * PX_TO_PT;
    let natural_h = (img.height as f32).max(1.0) * PX_TO_PT;
    let image_ref = node.image.as_ref();
    let fit = image_ref.map(|r| r.object_fit).unwrap_or(0);
    let (draw_w, draw_h) = match fit {
        1 => {
            let s = (box_w / natural_w).min(box_h / natural_h);
            (natural_w * s, natural_h * s)
        }
        2 => {
            let s = (box_w / natural_w).max(box_h / natural_h);
            (natural_w * s, natural_h * s)
        }
        3 => (natural_w, natural_h),
        4 => {
            let s = (box_w / natural_w).min(box_h / natural_h).min(1.0);
            (natural_w * s, natural_h * s)
        }
        _ => (box_w, box_h),
    };
    let free_w = box_w - draw_w;
    let free_h = box_h - draw_h;
    let x_pct = image_ref.map(|r| r.object_position_x_pct).unwrap_or(0.5);
    let x_offset_pt = image_ref
        .map(|r| r.object_position_x_offset_px)
        .unwrap_or(0.0)
        * PX_TO_PT;
    let y_pct = image_ref.map(|r| r.object_position_y_pct).unwrap_or(0.5);
    let y_offset_pt = image_ref
        .map(|r| r.object_position_y_offset_px)
        .unwrap_or(0.0)
        * PX_TO_PT;
    let draw_x = box_x + free_w * x_pct + x_offset_pt;
    let draw_y = box_bottom + free_h * (1.0 - y_pct) - y_offset_pt;
    (draw_x, draw_y, draw_w, draw_h)
}

fn image_needs_clip(
    node: &Node,
    draw_x: f32,
    draw_y: f32,
    draw_w: f32,
    draw_h: f32,
    box_x: f32,
    box_bottom: f32,
    box_w: f32,
    box_h: f32,
) -> bool {
    node.radius.is_some()
        || draw_x < box_x - 0.01
        || draw_y < box_bottom - 0.01
        || draw_x + draw_w > box_x + box_w + 0.01
        || draw_y + draw_h > box_bottom + box_h + 0.01
}

fn draw_node(
    snap: &Snapshot,
    fontctx: &FontCtx,
    geo: &Geo,
    children: &[Vec<usize>],
    page_buckets: &[Option<Vec<Vec<usize>>>],
    subtree_min_y: &[f32],
    subtree_max_y: &[f32],
    idx: usize,
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
    out: &mut String,
    image_ids: &mut Vec<u32>,
) {
    let node = &snap.nodes[idx];
    if node.render_mode == 2 {
        return;
    }
    // position: fixed nodes are drawn via the dedicated per-page fixed overlay pass
    // (unless explicitly invoked from draw_subtree_cloned_on_page where page == 0..total
    // and we distinguish via a thread-local flag).
    if node
        .ext
        .as_ref()
        .map(|e| e.position_kind == crate::snapshot::POS_FIXED)
        .unwrap_or(false)
        && !IN_FIXED_OVERLAY.with(|c| c.get())
    {
        return;
    }

    let band_top = page as f32 * content_h_px;
    let band_bottom = (page + 1) as f32 * content_h_px;
    if subtree_min_y[idx] >= band_bottom || subtree_max_y[idx] <= band_top {
        return;
    }
    let vis = node.y < band_bottom && (node.y + node.h) > band_top;
    let opacity = node.opacity.unwrap_or(1.0).clamp(0.0, 1.0);
    let use_opacity = opacity < 0.999;
    if use_opacity {
        out.push_str("q\n");
        out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(opacity))));
    }

    match node.kind {
        0 => {
            if vis && node.render_mode == 0 {
                draw_box(snap, geo, node, page, content_h_px, page_h_pt, out);
                // Draw CSS multi-column column-rule dividers when column_count > 1.
                if let Some(ext) = &node.ext {
                    if ext.column_count > 1 && ext.column_rule_w_px > 0.0 && ext.column_rule_style != 0 {
                        if let Some(frag) = box_fragment_pt(snap, geo, node, page, content_h_px, page_h_pt) {
                            let cols = ext.column_count as f32;
                            let gap_pt = ext.column_gap_px * PX_TO_PT;
                            let col_w = (frag.w - gap_pt * (cols - 1.0)) / cols;
                            if col_w > 0.0 {
                                let c = ext.column_rule_color;
                                out.push_str("q\n");
                                out.push_str(&format!(
                                    "{} {} {} RG {} w\n",
                                    f(c[0]),
                                    f(c[1]),
                                    f(c[2]),
                                    f(ext.column_rule_w_px * PX_TO_PT)
                                ));
                                if ext.column_rule_style == 2 {
                                    out.push_str("[3 3] 0 d\n");
                                }
                                for k in 1..ext.column_count {
                                    let rx = frag.x0 + col_w * k as f32 + gap_pt * (k as f32 - 0.5);
                                    out.push_str(&format!(
                                        "{} {} m {} {} l S\n",
                                        f(rx),
                                        f(frag.bottom),
                                        f(rx),
                                        f(frag.bottom + frag.h)
                                    ));
                                }
                                out.push_str("Q\n");
                            }
                        }
                    }
                }
            }
            let clip = vis && node.overflow_hidden;
            if clip {
                out.push_str("q\n");
                if let Some(frag) = box_fragment_pt(snap, geo, node, page, content_h_px, page_h_pt) {
                    if let Some(radii) = fragment_radii_pt(node, frag.w, frag.h, frag.first, frag.last) {
                        push_rounded_rect_path(out, frag.x0, frag.bottom, frag.w, frag.h, radii);
                        out.push_str("W n\n");
                    } else {
                        out.push_str(&format!(
                            "{} {} {} {} re W n\n",
                            f(frag.x0),
                            f(frag.bottom),
                            f(frag.w),
                            f(frag.h)
                        ));
                    }
                }
            }
            let kids_slice: &[usize] = match &page_buckets[idx] {
                Some(buckets) => &buckets[page as usize],
                None => &children[idx],
            };
            for &c in kids_slice.iter() {
                draw_node(
                    snap,
                    fontctx,
                    geo,
                    children,
                    page_buckets,
                    subtree_min_y,
                    subtree_max_y,
                    c,
                    page,
                    content_h_px,
                    page_h_pt,
                    out,
                    image_ids,
                );
            }
            if clip {
                out.push_str("Q\n");
            }
        }
        1 => {
            if node.render_mode != 2 {
                if snap.config.tagged {
                    let has_page_lines = node.lines.iter().any(|l| l.page == page);
                    if has_page_lines {
                        let (tag, alt) = crate::tagged::resolve_leaf_tag(snap, idx);
                        let mcid = CURRENT_PAGE_LEAVES.with(|l| {
                            let mut v = l.borrow_mut();
                            let id = v.len() as u32;
                            v.push(crate::tagged::MarkedLeaf { mcid: id, tag, alt });
                            id
                        });
                        out.push_str(&format!("/{} <</MCID {}>> BDC\n", tag, mcid));
                        draw_text_lines(snap, fontctx, geo, node, page, content_h_px, page_h_pt, out);
                        out.push_str("EMC\n");
                    } else {
                        draw_text_lines(snap, fontctx, geo, node, page, content_h_px, page_h_pt, out);
                    }
                } else {
                    draw_text_lines(snap, fontctx, geo, node, page, content_h_px, page_h_pt, out);
                }
            }
        }
        2 => {
            if vis && node.render_mode != 2 {
                let mut tagged_open = false;
                if snap.config.tagged {
                    let (tag, alt) = crate::tagged::resolve_leaf_tag(snap, idx);
                    let mcid = CURRENT_PAGE_LEAVES.with(|l| {
                        let mut v = l.borrow_mut();
                        let id = v.len() as u32;
                        v.push(crate::tagged::MarkedLeaf { mcid: id, tag, alt });
                        id
                    });
                    out.push_str(&format!("/{} <</MCID {}>> BDC\n", tag, mcid));
                    tagged_open = true;
                }
                draw_box_bg(snap, geo, node, page, content_h_px, page_h_pt, out);
                if let Some(img) = node.image.as_ref() {
                    if let Some(src) = find_image(snap, img.id) {
                        let (x0, bottom, w, h) = rect_pt(snap, geo, node, page, content_h_px, page_h_pt);
                        let (draw_x, draw_y, draw_w, draw_h) = image_draw_rect_pt(node, src, x0, bottom, w, h);
                        let needs_clip = image_needs_clip(node, draw_x, draw_y, draw_w, draw_h, x0, bottom, w, h);
                        if needs_clip {
                            out.push_str("q\n");
                            if let Some(radii) = rounded_rect_radii_pt(node, w, h) {
                                push_rounded_rect_path(out, x0, bottom, w, h, radii);
                                out.push_str("W n\n");
                            } else {
                                out.push_str(&format!(
                                    "{} {} {} {} re W n\n",
                                    f(x0),
                                    f(bottom),
                                    f(w),
                                    f(h)
                                ));
                            }
                        }
                        out.push_str(&format!(
                            "q {} 0 0 {} {} {} cm /Im{} Do Q\n",
                            f(draw_w),
                            f(draw_h),
                            f(draw_x),
                            f(draw_y),
                            img.id
                        ));
                        if needs_clip {
                            out.push_str("Q\n");
                        }
                        if !image_ids.contains(&img.id) {
                            image_ids.push(img.id);
                        }
                    }
                }
                draw_box_border(snap, geo, node, page, content_h_px, page_h_pt, out);
                if tagged_open {
                    out.push_str("EMC\n");
                }
            }
        }
        _ => {}
    }
    if use_opacity {
        out.push_str("Q\n");
    }
}

fn draw_box_bg(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
    let Some(frag) = box_fragment_pt(snap, geo, node, page, content_h_px, page_h_pt) else {
        return;
    };
    let radii = fragment_radii_pt(node, frag.w, frag.h, frag.first, frag.last);
    if let Some(bg) = node.bg {
        if bg[3] > 0.001 {
            out.push_str("q\n");
            out.push_str(&format!("{} {} {} rg\n", f(bg[0]), f(bg[1]), f(bg[2])));
            if let Some(radii) = radii {
                push_rounded_rect_path(out, frag.x0, frag.bottom, frag.w, frag.h, radii);
                out.push_str("f\n");
            } else {
                out.push_str(&format!(
                    "{} {} {} {} re f\n",
                    f(frag.x0),
                    f(frag.bottom),
                    f(frag.w),
                    f(frag.h)
                ));
            }
            out.push_str("Q\n");
        }
    }
}

fn draw_box_shadow(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
    if node.shadow.is_empty() {
        return;
    }
    let Some(frag) = box_fragment_pt(snap, geo, node, page, content_h_px, page_h_pt) else {
        return;
    };
    let base_radii = fragment_radii_pt(node, frag.w, frag.h, frag.first, frag.last);
    // CSS paints shadow layers first-to-last with earlier layers on top, so draw
    // in reverse order to stack them correctly.
    for shadow in node.shadow.iter().rev() {
        if shadow.color[3] <= 0.001 {
            continue;
        }
        draw_one_shadow(shadow, frag.x0, frag.bottom, frag.w, frag.h, base_radii, out);
    }
}

fn draw_one_shadow(
    shadow: &BoxShadow,
    x0: f32,
    bottom: f32,
    w: f32,
    h: f32,
    base_radii: Option<[f32; 4]>,
    out: &mut String,
) {
    let dx = shadow.x * PX_TO_PT;
    let dy = -shadow.y * PX_TO_PT;
    let spread = shadow.spread.max(0.0) * PX_TO_PT;
    let blur = shadow.blur.max(0.0) * PX_TO_PT;
    if blur <= 0.01 {
        let alpha = shadow.color[3].clamp(0.0, 1.0);
        if alpha <= 0.001 {
            return;
        }
        let sx = x0 + dx - spread;
        let sy = bottom + dy - spread;
        let sw = w + spread * 2.0;
        let sh = h + spread * 2.0;
        out.push_str("q\n");
        out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
        out.push_str(&format!(
            "{} {} {} rg\n",
            f(shadow.color[0]),
            f(shadow.color[1]),
            f(shadow.color[2])
        ));
        if let Some(radii) = expanded_radii(base_radii, spread) {
            push_rounded_rect_path(out, sx, sy, sw, sh, radii);
            out.push_str("f\n");
        } else {
            out.push_str(&format!("{} {} {} {} re f\n", f(sx), f(sy), f(sw), f(sh)));
        }
        out.push_str("Q\n");
        return;
    }
    for (blur_mul, alpha_mul) in SHADOW_LAYERS {
        let alpha = (shadow.color[3] * alpha_mul).clamp(0.0, 1.0);
        if alpha <= 0.001 {
            continue;
        }
        let expand = spread + blur * blur_mul;
        let sx = x0 + dx - expand;
        let sy = bottom + dy - expand;
        let sw = w + expand * 2.0;
        let sh = h + expand * 2.0;
        out.push_str("q\n");
        out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
        out.push_str(&format!(
            "{} {} {} rg\n",
            f(shadow.color[0]),
            f(shadow.color[1]),
            f(shadow.color[2])
        ));
        if let Some(radii) = expanded_radii(base_radii, expand) {
            push_rounded_rect_path(out, sx, sy, sw, sh, radii);
            out.push_str("f\n");
        } else {
            out.push_str(&format!("{} {} {} {} re f\n", f(sx), f(sy), f(sw), f(sh)));
        }
        out.push_str("Q\n");
    }
}

fn draw_box_border(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
    let Some(frag) = box_fragment_pt(snap, geo, node, page, content_h_px, page_h_pt) else {
        return;
    };
    let x0 = frag.x0;
    let bottom = frag.bottom;
    let w = frag.w;
    let h = frag.h;
    let radii = fragment_radii_pt(node, w, h, frag.first, frag.last);
    if let Some(b) = &node.border {
        let mut widths = b.w;
        if !frag.first {
            widths[0] = 0.0;
        }
        if !frag.last {
            widths[2] = 0.0;
        }
        // Rounded-rect fast path: when width, style, radii AND color are uniform
        // across all four sides, draw the border ring as a fill instead of
        // centering a stroke on the outer edge. Browser borders live inside the
        // border box; stroking the outer path loses half the line outside the box
        // and makes thin top borders look missing in raster comparisons.
        if frag.first && frag.last {
            if let (Some(radii), Some(bw), Some(style), Some(col)) = (
                radii,
                uniform_border_width_pt(node),
                uniform_border_style(node),
                uniform_border_color(node),
            ) {
                let alpha = col[3];
                let use_alpha = alpha > 0.0 && alpha < 0.999;
                if use_alpha {
                    out.push_str("q\n");
                    out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
                }
                if style == BORDER_SOLID {
                    out.push_str(&format!("{} {} {} rg\n", f(col[0]), f(col[1]), f(col[2])));
                    push_rounded_rect_path(out, x0, bottom, w, h, radii);
                    let inner_x = x0 + bw;
                    let inner_bottom = bottom + bw;
                    let inner_w = (w - bw * 2.0).max(0.0);
                    let inner_h = (h - bw * 2.0).max(0.0);
                    if inner_w > 0.01 && inner_h > 0.01 {
                        if let Some(inner_radii) = inset_radii(radii, bw) {
                            push_rounded_rect_path(out, inner_x, inner_bottom, inner_w, inner_h, inner_radii);
                        } else {
                            out.push_str(&format!(
                                "{} {} {} {} re\n",
                                f(inner_x),
                                f(inner_bottom),
                                f(inner_w),
                                f(inner_h)
                            ));
                        }
                    }
                    out.push_str("f*\n");
                } else {
                    // Dashed borders still rely on stroke semantics.
                    out.push_str(&format!("{} {} {} RG {} w\n", f(col[0]), f(col[1]), f(col[2]), f(bw)));
                    set_dash(out, style, bw);
                    push_rounded_rect_path(out, x0, bottom, w, h, radii);
                    out.push_str("S\n");
                    out.push_str("[] 0 d\n");
                }
                if use_alpha {
                    out.push_str("Q\n");
                }
                return;
            }
        }
        let top_pt = bottom + h;
        let right = x0 + w;
        let fill_side_with_clip = |side: usize, bw_px: f32, col: &[f32; 4], out: &mut String| {
            let Some(radii) = radii else {
                return;
            };
            if bw_px <= 0.0 {
                return;
            }
            let alpha = col[3];
            if alpha <= 0.0 {
                return;
            }
            let bw = bw_px * PX_TO_PT;
            let (rx, ry, rw, rh) = match side {
                0 => (x0, top_pt - bw, w, bw),
                1 => (right - bw, bottom, bw, h),
                2 => (x0, bottom, w, bw),
                3 => (x0, bottom, bw, h),
                _ => return,
            };
            out.push_str("q\n");
            if alpha < 0.999 {
                out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
            }
            push_rounded_rect_path(out, x0, bottom, w, h, radii);
            out.push_str("W n\n");
            out.push_str(&format!("{} {} {} rg\n", f(col[0]), f(col[1]), f(col[2])));
            out.push_str(&format!("{} {} {} {} re f\n", f(rx), f(ry), f(rw), f(rh)));
            out.push_str("Q\n");
        };
        let fill_side_rect = |side: usize, bw_px: f32, col: &[f32; 4], out: &mut String| {
            if bw_px <= 0.0 {
                return;
            }
            let alpha = col[3];
            if alpha <= 0.001 {
                return;
            }
            let bw = bw_px * PX_TO_PT;
            let (rx, ry, rw, rh) = match side {
                0 => (x0, top_pt - bw, w, bw),
                1 => (right - bw, bottom, bw, h),
                2 => (x0, bottom, w, bw),
                3 => (x0, bottom, bw, h),
                _ => return,
            };
            out.push_str("q\n");
            if alpha < 0.999 {
                out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
            }
            out.push_str(&format!("{} {} {} rg\n", f(col[0]), f(col[1]), f(col[2])));
            out.push_str(&format!("{} {} {} {} re f\n", f(rx), f(ry), f(rw), f(rh)));
            out.push_str("Q\n");
        };
        let stroke_side = |bw_px: f32, style: u8, col: &[f32; 4], path: &str, out: &mut String| {
            if bw_px <= 0.0 {
                return;
            }
            let alpha = col[3];
            let use_alpha = alpha > 0.0 && alpha < 0.999;
            if use_alpha {
                out.push_str("q\n");
                out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(alpha))));
            }
            let bw = bw_px * PX_TO_PT;
            out.push_str(&format!("{} {} {} RG {} w\n", f(col[0]), f(col[1]), f(col[2]), f(bw)));
            set_dash(out, style, bw);
            out.push_str(path);
            out.push_str("[] 0 d\n");
            if use_alpha {
                out.push_str("Q\n");
            }
        };
        if b.s[0] == BORDER_SOLID {
            if radii.is_some() {
                fill_side_with_clip(0, widths[0], &b.c[0], out);
            } else {
                fill_side_rect(0, widths[0], &b.c[0], out);
            }
        } else {
            stroke_side(
                widths[0], b.s[0], &b.c[0],
                &format!("{} {} m {} {} l S\n", f(x0), f(top_pt), f(right), f(top_pt)),
                out,
            );
        }
        if b.s[1] == BORDER_SOLID {
            if radii.is_some() {
                fill_side_with_clip(1, widths[1], &b.c[1], out);
            } else {
                fill_side_rect(1, widths[1], &b.c[1], out);
            }
        } else {
            stroke_side(
                widths[1], b.s[1], &b.c[1],
                &format!("{} {} m {} {} l S\n", f(right), f(top_pt), f(right), f(bottom)),
                out,
            );
        }
        if b.s[2] == BORDER_SOLID {
            if radii.is_some() {
                fill_side_with_clip(2, widths[2], &b.c[2], out);
            } else {
                fill_side_rect(2, widths[2], &b.c[2], out);
            }
        } else {
            stroke_side(
                widths[2], b.s[2], &b.c[2],
                &format!("{} {} m {} {} l S\n", f(x0), f(bottom), f(right), f(bottom)),
                out,
            );
        }
        if b.s[3] == BORDER_SOLID {
            if radii.is_some() {
                fill_side_with_clip(3, widths[3], &b.c[3], out);
            } else {
                fill_side_rect(3, widths[3], &b.c[3], out);
            }
        } else {
            stroke_side(
                widths[3], b.s[3], &b.c[3],
                &format!("{} {} m {} {} l S\n", f(x0), f(top_pt), f(x0), f(bottom)),
                out,
            );
        }
    }
}

fn draw_box(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
    draw_box_shadow(snap, geo, node, page, content_h_px, page_h_pt, out);
    draw_box_bg(snap, geo, node, page, content_h_px, page_h_pt, out);
    draw_box_border(snap, geo, node, page, content_h_px, page_h_pt, out);
}

/// Resolve `${currentPage}` / `${totalPages}` placeholders.
fn resolve_placeholders(content: &str, page: u32, total: u32) -> String {
    let cur = format!("{}", page + 1);
    let tot = format!("{}", total);
    content
        .replace("${currentPage}", &cur)
        .replace("${totalPages}", &tot)
        .replace("{{page}}", &cur)
        .replace("{{pages}}", &tot)
}

/// Whether text contains any char outside the WinAnsi range.
fn has_non_latin(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        u > 0xFF && !matches!(u, 0x20AC | 0x201A | 0x0192 | 0x201E | 0x2026 | 0x2020
            | 0x2021 | 0x02C6 | 0x2030 | 0x0160 | 0x2039 | 0x0152 | 0x017D
            | 0x2018 | 0x2019 | 0x201C | 0x201D | 0x2022 | 0x2013 | 0x2014
            | 0x02DC | 0x2122 | 0x0161 | 0x203A | 0x0153 | 0x017E | 0x0178)
    })
}

fn is_monospace_family(family: &str) -> bool {
    let lower = family.to_ascii_lowercase();
    lower.contains("courier")
        || lower.contains("monospace")
        || lower.contains("consolas")
        || lower.contains("menlo")
        || lower.contains("monaco")
        || lower.contains("sfmono")
        || lower.contains("sf mono")
        || lower.contains("jetbrains mono")
        || lower.contains("fira code")
        || lower.contains("fira mono")
}

fn latin_font_token(family: &str, weight: u16, italic: u8) -> &'static str {
    if is_monospace_family(family) {
        if weight >= 700 {
            if italic != 0 { "/FCBI" } else { "/FCB" }
        } else if italic != 0 {
            "/FCI"
        } else {
            "/FC"
        }
    } else if weight >= 700 {
        if italic != 0 { "/F1BI" } else { "/F1B" }
    } else if italic != 0 {
        "/F1I"
    } else {
        "/F1"
    }
}

/// Faux (synthetic) bold: the requested weight is bold but the embedded face we
/// ended up selecting is not. Browsers synthesize a bold face in this case
/// (e.g. a CJK font registered at a single weight), so an unemboldened PDF looks
/// noticeably lighter than the page it was captured from. Emulate it by filling
/// *and* stroking the glyph outlines (PDF text render mode 2).
fn needs_faux_bold(requested_weight: u16, face_weight: u16) -> bool {
    requested_weight >= 700 && face_weight < 700
}

/// Stroke width for faux bold, in PDF user units (points). Mirrors Skia's
/// `fakeBoldStrokeWidth` heuristic used by Chrome/Edge: text_size / 24 at 9pt
/// and below, text_size / 32 at 36pt and above, interpolated in between.
fn faux_bold_stroke_pt(fs_pt: f32) -> f32 {
    let lo = fs_pt / 24.0;
    let hi = fs_pt / 32.0;
    if fs_pt <= 9.0 {
        lo
    } else if fs_pt >= 36.0 {
        hi
    } else {
        let t = (fs_pt - 9.0) / (36.0 - 9.0);
        lo + (hi - lo) * t
    }
}

/// Emit the text-render-mode (and, for faux bold, stroke color/width) prefix for
/// one same-font run. `hidden` is the invisible ActualText companion (mode 3),
/// which must never be emboldened into visibility.
fn push_text_render_mode(out: &mut String, color: [f32; 4], fs_pt: f32, faux_bold: bool, hidden: bool) {
    if faux_bold && !hidden {
        out.push_str(&format!(
            "{} {} {} RG\n{} w\n2 Tr\n",
            f(color[0]),
            f(color[1]),
            f(color[2]),
            f(faux_bold_stroke_pt(fs_pt))
        ));
    } else if hidden {
        out.push_str("3 Tr\n");
    } else {
        out.push_str("0 Tr\n");
    }
}

fn select_cid_font<'a>(
    fontctx: &'a FontCtx,
    family: &str,
    weight: u16,
    italic: u8,
    text: &str,
) -> Option<&'a CidFont> {
    fontctx
        .select(family, weight, italic)
        .or_else(|| {
            // 仅当文本含非拉丁字符时才回退到 CID 字体；纯拉丁文本用
            // Helvetica 即可，避免思源黑体西文字宽与浏览器系统字体差异
            // 累积成 per-line 的 x 漂移（text-x-drift）。
            if has_non_latin(text) {
                fontctx.fallback_cid(weight, italic)
            } else {
                None
            }
        })
}

fn collect_used_cid_run(fontctx: &FontCtx, family: &str, weight: u16, italic: u8, text: &str) {
    let normalized = normalize_text_for_pdf(text, false);
    if normalized.is_empty() {
        return;
    }
    if let Some(cf) = select_cid_font(fontctx, family, weight, italic, &normalized) {
        let primary_idx = (cf.key - 2) as usize;
        let _ = fontctx.shape(primary_idx, weight, italic, &normalized, true);
    }
}

const TEXT_DECORATION_UNDERLINE: u8 = 0x01;
const TEXT_DECORATION_LINE_THROUGH: u8 = 0x02;
const TEXT_DECORATION_OVERLINE: u8 = 0x04;

fn auto_decoration_thickness_px(font_size_px: f32) -> f32 {
    (font_size_px / 16.0).max(1.0)
}

fn draw_text_decoration_segment(
    color: [f32; 4],
    thickness_pt: f32,
    x0_pt: f32,
    x1_pt: f32,
    y_pt: f32,
    out: &mut String,
) {
    if thickness_pt <= 0.0 || x1_pt <= x0_pt {
        return;
    }
    out.push_str(&format!(
        "{} {} {} RG {} w\n{} {} m {} {} l S\n",
        f(color[0]),
        f(color[1]),
        f(color[2]),
        f(thickness_pt),
        f(x0_pt),
        f(y_pt),
        f(x1_pt),
        f(y_pt)
    ));
}

fn draw_text_decorations(
    snap: &Snapshot,
    geo: &Geo,
    font: &crate::snapshot::Font,
    line: &crate::snapshot::Line,
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
    baseline_px: f32,
    out: &mut String,
) {
    if font.decoration_line_mask == 0 {
        return;
    }
    let thickness_px = if font.decoration_thickness_px > 0.0 {
        font.decoration_thickness_px
    } else {
        auto_decoration_thickness_px(font.size_px)
    };
    let thickness_pt = thickness_px * PX_TO_PT;
    let x0_pt = snap.margin_left + line.x * PX_TO_PT;
    let x1_pt = x0_pt + line.w * PX_TO_PT;
    let band_top = page as f32 * content_h_px;
    let y_to_pt = |doc_y_px: f32| {
        page_h_pt - snap.margin_top - geo.header_h_pt - (doc_y_px - band_top) * PX_TO_PT
    };

    if font.decoration_line_mask & TEXT_DECORATION_UNDERLINE != 0 {
        let underline_offset_px = (font.size_px * 0.08).max(thickness_px * 0.5);
        draw_text_decoration_segment(
            font.color,
            thickness_pt,
            x0_pt,
            x1_pt,
            y_to_pt(baseline_px + underline_offset_px),
            out,
        );
    }
    if font.decoration_line_mask & TEXT_DECORATION_LINE_THROUGH != 0 {
        draw_text_decoration_segment(
            font.color,
            thickness_pt,
            x0_pt,
            x1_pt,
            y_to_pt(baseline_px - font.size_px * 0.3),
            out,
        );
    }
    if font.decoration_line_mask & TEXT_DECORATION_OVERLINE != 0 {
        draw_text_decoration_segment(
            font.color,
            thickness_pt,
            x0_pt,
            x1_pt,
            y_to_pt(baseline_px - ASCENT * font.size_px + thickness_px * 0.5),
            out,
        );
    }
}

fn collect_used_cid_gids(snap: &Snapshot, fontctx: &FontCtx, total: u32) {
    for node in snap.nodes.iter() {
        if node.kind != 1 {
            continue;
        }
        let font = match node.font.as_ref() {
            Some(f) => f,
            None => continue,
        };
        let txt = match node.text.as_ref() {
            Some(t) => t,
            None => continue,
        };
        for line in node.lines.iter() {
            let txt_len = txt.len();
            let s = (line.start as usize).min(txt_len);
            let e = (line.end as usize).min(txt_len);
            if e <= s {
                continue;
            }
            let normalized = prepare_text_for_pdf(&txt[s..e], font.preserve_whitespace);
            if normalized.is_empty() {
                continue;
            }
            if let Some(cf) = select_cid_font(fontctx, &font.family, font.weight, font.italic, &normalized) {
                let primary_idx = (cf.key - 2) as usize;
                let _ = fontctx.shape(primary_idx, font.weight, font.italic, &normalized, true);
            }
        }
    }

    for page in 0..total {
        let (header, footer) = if !snap.per_page_hf.is_empty() {
            let i = (page as usize).min(snap.per_page_hf.len() - 1);
            let hf = &snap.per_page_hf[i];
            (hf.header.as_ref(), hf.footer.as_ref())
        } else if let Some((h, f)) = &snap.config.static_hf {
            (h.as_ref(), f.as_ref())
        } else {
            (None, None)
        };
        if let Some(h) = header {
            for slot in h.slots.iter() {
                let content = resolve_placeholders(&slot.content, page, total);
                collect_used_cid_run(fontctx, &slot.family, slot.weight, slot.italic, &content);
            }
        }
        if let Some(f) = footer {
            for slot in f.slots.iter() {
                let content = resolve_placeholders(&slot.content, page, total);
                collect_used_cid_run(fontctx, &slot.family, slot.weight, slot.italic, &content);
            }
        }
        for rule in &snap.config.page_rules {
            for mbox in &rule.margin_boxes {
                let content = resolve_placeholders(&mbox.content, page, total);
                collect_used_cid_run(fontctx, &mbox.family, mbox.weight, mbox.italic, &content);
            }
        }
        if let Some(watermark) = resolve_page_watermark(snap, page) {
            if watermark.kind != 0 {
                continue;
            }
            let content = resolve_placeholders(&watermark.text, page, total);
            collect_used_cid_run(
                fontctx,
                &watermark.family,
                watermark.weight,
                watermark.italic,
                &content,
            );
        }
    }

    fontctx.prepare_subset_maps();
}

fn draw_text_lines(
    snap: &Snapshot,
    fontctx: &FontCtx,
    geo: &Geo,
    node: &Node,
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
    out: &mut String,
) {
    let font = match node.font.as_ref() {
        Some(f) => f,
        None => return,
    };
    let txt = match node.text.as_ref() {
        Some(t) => t,
        None => return,
    };
    let fs_pt = font.size_px * PX_TO_PT;
    let color = font.color;
    let color_op = format!("{} {} {} rg\n", f(color[0]), f(color[1]), f(color[2]));

    for (line_idx, line) in node.lines.iter().enumerate() {
        if line.page != page {
            continue;
        }
        let txt_len = txt.len();
        let s = (line.start as usize).min(txt_len);
        let mut e = (line.end as usize).min(txt_len);
        if e < s {
            e = s;
        }
        if e <= s {
            continue;
        }
        let seg = &txt[s..e];
        if seg.is_empty() {
            continue;
        }
        let normalized = prepare_text_for_pdf(seg, font.preserve_whitespace);
        if normalized.is_empty() {
            continue;
        }
        let allow_justify = font.align == 3 && line_idx + 1 < node.lines.len();
        let cid = select_cid_font(fontctx, &font.family, font.weight, font.italic, &normalized);
        let actual_text_hex = if node.render_mode == 3 || node.opacity.unwrap_or(1.0) <= 0.001 {
            Some(pdf_utf16_hex(&normalized))
        } else {
            None
        };

        let baseline_px = line.draw_y + (line.h - font.size_px) / 2.0 + ASCENT * font.size_px;
        let y_pt = page_h_pt - snap.margin_top - geo.header_h_pt
            - (baseline_px - page as f32 * content_h_px) * PX_TO_PT;

        out.push_str(&color_op);
        if let Some(actual_text) = actual_text_hex.as_ref() {
            out.push_str(&format!("/Span << /ActualText <{}> >> BDC\n", actual_text));
        }
        out.push_str("BT\n");
        // Tr (text render mode) is a persistent graphics-state parameter: it is
        // NOT reset by BT/ET, only by q/Q. Always emit it explicitly so an
        // earlier invisible-text run (e.g. an icon's ActualText companion) can
        // never leak render mode 3 into later, normally-visible text.
        if node.render_mode == 3 {
            out.push_str("3 Tr\n");
        } else {
            out.push_str("0 Tr\n");
        }

        if let Some(cf) = cid {
            // Per-glyph font fallback: a single line may mix the primary font
            // (e.g. CJK) with fallback fonts (e.g. a math/symbol font) for chars
            // the primary lacks. Shape once, then emit one text-show per run of
            // consecutive same-font glyphs, repositioning with an absolute Tm.
            let primary_idx = (cf.key - 2) as usize;
            let glyphs = fontctx.shape(primary_idx, font.weight, font.italic, &normalized, false);
            if glyphs.is_empty() {
                out.push_str("ET\n");
                if actual_text_hex.is_some() {
                    out.push_str("EMC\n");
                }
                continue;
            }
            let char_count = glyphs.len() as f32;
            let space_count = glyphs.iter().filter(|g| g.is_space).count() as f32;
            let sum_glyph_w_px: f32 = glyphs
                .iter()
                .map(|g| (g.width_1000 as f32 / 1000.0) * font.size_px)
                .sum();
            let base_extra_px = font.letter_spacing_px * char_count
                + font.word_spacing_px * space_count;
            let base_text_w_px = sum_glyph_w_px + base_extra_px;
            let justify_extra_px = if allow_justify && space_count > 0.0 {
                (line.w - base_text_w_px).max(0.0)
            } else {
                0.0
            };
            let justify_word_spacing_px = if justify_extra_px > 0.0 && space_count > 0.0 {
                justify_extra_px / space_count
            } else {
                0.0
            };
            // Per-glyph advance applied by the PDF viewer inside each Tj.
            let tc_px = font.letter_spacing_px;
            let tw_px = font.word_spacing_px + justify_word_spacing_px;
            // `line.x` is the browser's own getClientRects() bounding box for this
            // text run (src/snapshot.ts), i.e. text-align has already been applied
            // by the browser. Re-deriving the aligned x from a WASM-measured width
            // (as align 1/2 used to) drifts whenever our font metrics don't exactly
            // match the browser's — e.g. a Latin webfont without a CID resource
            // falls back to Helvetica here, whose advance widths differ.
            let x_left_px = line.x;
            let tc_pt = if tc_px != 0.0 { tc_px * PX_TO_PT } else { 0.0 };
            let tw_pt = if tw_px != 0.0 { tw_px * PX_TO_PT } else { 0.0 };

            let mut gi = 0usize;
            let mut pen_px = 0.0f32; // advance from the line text start, in px
            while gi < glyphs.len() {
                let seg_font_idx = glyphs[gi].font_idx;
                let seg_start_pen = pen_px;
                let mut gbytes: Vec<u8> = Vec::new();
                while gi < glyphs.len() && glyphs[gi].font_idx == seg_font_idx {
                    let g = &glyphs[gi];
                    match seg_font_idx {
                        Some(font_idx) => {
                            let draw_gid = fontctx.cid[font_idx].subset_gid(g.old_gid);
                            gbytes.push((draw_gid >> 8) as u8);
                            gbytes.push((draw_gid & 0xff) as u8);
                        }
                        None => {
                            if let Some(b) = g.latin_byte {
                                gbytes.push(b);
                            }
                        }
                    }
                    pen_px += (g.width_1000 as f32 / 1000.0) * font.size_px + tc_px;
                    if g.is_space {
                        pen_px += tw_px;
                    }
                    gi += 1;
                }
                if gbytes.is_empty() {
                    continue;
                }
                let seg_x_pt = snap.margin_left + (x_left_px + seg_start_pen) * PX_TO_PT;
                let font_op = match seg_font_idx {
                    Some(font_idx) => format!("/F{} {} Tf\n", fontctx.cid[font_idx].key, f(fs_pt)),
                    None => format!("{} {} Tf\n", latin_font_token(&font.family, font.weight, font.italic), f(fs_pt)),
                };
                out.push_str(&font_op);
                // A CID segment needs faux bold when bold was requested but the
                // selected face is not bold; Latin segments fall back to the real
                // Base14 bold face (/F1B), so they never need it.
                // Faux bold paints the run twice (fill + stroke), so for
                // translucent text it would double the effective alpha and leave
                // a darker halo around every glyph. Only synthesize bold when the
                // run is painted fully opaque.
                let opaque = color[3] >= 0.999 && node.opacity.unwrap_or(1.0) >= 0.999;
                let seg_faux = opaque && matches!(
                    seg_font_idx,
                    Some(font_idx) if needs_faux_bold(font.weight, fontctx.cid[font_idx].weight)
                );
                push_text_render_mode(out, color, fs_pt, seg_faux, node.render_mode == 3);
                out.push_str(&format!("{} Tc\n", f(tc_pt)));
                out.push_str(&format!("{} Tw\n", f(tw_pt)));
                out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(seg_x_pt), f(y_pt)));
                out.push_str(&format!("<{}> Tj\n", hex(&gbytes)));
            }
        } else {
            let bytes = encode_winansi(&normalized);
            if bytes.is_empty() {
                out.push_str("ET\n");
                if actual_text_hex.is_some() {
                    out.push_str("EMC\n");
                }
                continue;
            }
            let width_units = text_width_units(&bytes);
            let space_count = bytes.iter().filter(|&&b| b == b' ').count() as f32;
            let base_extra_px = font.letter_spacing_px * (bytes.len() as f32)
                + font.word_spacing_px * space_count;
            let base_text_w_px = (width_units as f32 / 1000.0) * font.size_px + base_extra_px;
            let justify_extra_px = if allow_justify && space_count > 0.0 {
                (line.w - base_text_w_px).max(0.0)
            } else {
                0.0
            };
            // See the CID branch above: line.x is already the browser-measured,
            // post-alignment position, so draw there directly instead of
            // re-deriving it from our own (possibly Helvetica-fallback) width.
            let x_pt = snap.margin_left + line.x * PX_TO_PT;
            let tc = if font.letter_spacing_px != 0.0 {
                font.letter_spacing_px * PX_TO_PT
            } else {
                0.0
            };
            let justify_word_spacing_px = if justify_extra_px > 0.0 && space_count > 0.0 {
                justify_extra_px / space_count
            } else {
                0.0
            };
            let tw = if font.word_spacing_px != 0.0 || justify_word_spacing_px != 0.0 {
                (font.word_spacing_px + justify_word_spacing_px) * PX_TO_PT
            } else {
                0.0
            };
            out.push_str(&format!("{} {} Tf\n", latin_font_token(&font.family, font.weight, font.italic), f(fs_pt)));
            out.push_str(&format!("{} Tc\n", f(tc)));
            out.push_str(&format!("{} Tw\n", f(tw)));
            out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(x_pt), f(y_pt)));
            out.push_str(&format!("<{}> Tj\n", hex(&bytes)));
        }
        out.push_str("ET\n");
        if actual_text_hex.is_some() {
            out.push_str("EMC\n");
        }
        if node.render_mode == 0 {
            draw_text_decorations(
                snap,
                geo,
                font,
                line,
                page,
                content_h_px,
                page_h_pt,
                baseline_px,
                out,
            );
        }
    }
}

fn hf_anchor_factors(position: u8) -> (f32, f32) {
    match position {
        0 => (0.5, 0.5), // center
        1 => (0.0, 0.5), // centerLeft
        2 => (1.0, 0.5), // centerRight
        3 => (0.5, 0.0), // centerTop
        4 => (0.5, 1.0), // centerBottom
        5 => (0.0, 0.0), // leftTop
        6 => (0.0, 1.0), // leftBottom
        7 => (1.0, 0.0), // rightTop
        8 => (1.0, 1.0), // rightBottom
        _ => (0.0, 0.0),
    }
}

fn draw_hf_slot(
    snap: &Snapshot,
    fontctx: &FontCtx,
    spec: &HFSpec,
    slot: &HFSlotSpec,
    page: u32,
    total: u32,
    page_h_pt: f32,
    is_header: bool,
    out: &mut String,
) {
    let content = resolve_placeholders(&slot.content, page, total);
    let normalized = normalize_text_for_pdf(&content, false);
    if normalized.is_empty() {
        return;
    }
    let fs_pt = slot.font_size_px * PX_TO_PT;
    let color = slot.color;
    let family = if slot.family.is_empty() { "Helvetica" } else { &slot.family };
    let weight = slot.weight;
    let italic = slot.italic;
    let [pt, pr, pb, pl] = spec.padding;

    // Band rect in PDF coords.
    let band_h_pt = spec.height_px * PX_TO_PT;
    let (band_top, band_bottom) = if is_header {
        let top = page_h_pt - snap.margin_top;
        (top, top - band_h_pt)
    } else {
        let bottom = snap.margin_bottom;
        (bottom + band_h_pt, bottom)
    };
    let inner_left = snap.margin_left + pl * PX_TO_PT;
    let inner_right = snap.page_width_pt - snap.margin_right - pr * PX_TO_PT;
    let inner_top = band_top - pt * PX_TO_PT;
    let inner_bottom = band_bottom + pb * PX_TO_PT;
    let inner_w = (inner_right - inner_left).max(0.0);
    let inner_h = (inner_top - inner_bottom).max(0.0);

    // Choose font + measure width.
    let cid_primary = select_cid_font(fontctx, family, weight, italic, &normalized);
    let (bytes, text_w_pt, cid_runs) = if let Some(cf) = cid_primary {
        let primary_idx = (cf.key - 2) as usize;
        let runs = encode_cid_with_fallback(fontctx, primary_idx, weight, italic, &normalized, false);
        let width_1000: u32 = runs.iter().map(|run| run.width_1000).sum();
        let first_bytes = runs
            .first()
            .map(|run| run.bytes.clone())
            .unwrap_or_default();
        (first_bytes, (width_1000 as f32 / 1000.0) * fs_pt, Some(runs))
    } else {
        let b = encode_winansi(&normalized);
        let w = (text_width_units(&b) as f32 / 1000.0) * fs_pt;
        (b, w, None)
    };
    if bytes.is_empty() && cid_runs.as_ref().map(|runs| runs.is_empty()).unwrap_or(true) {
        return;
    }

    let (x_pt, y_pt) = if slot.position == 9 {
        let x_pt = slot.custom.map(|(x, _)| snap.margin_left + x * PX_TO_PT).unwrap_or(inner_left);
        let y_pt = slot
            .custom
            .map(|(_, y)| band_bottom + (band_top - band_bottom) - y * PX_TO_PT - ASCENT * fs_pt)
            .unwrap_or_else(|| inner_bottom + (inner_h - fs_pt) / 2.0 + ASCENT * fs_pt);
        (x_pt, y_pt)
    } else {
        let (target_x, target_y, anchor) = if slot.position == 10 {
            if let Some(custom) = slot.custom_position.as_ref() {
                (
                    inner_left + inner_w * custom.x_pct + custom.x_offset_px * PX_TO_PT,
                    inner_top - inner_h * custom.y_pct - custom.y_offset_px * PX_TO_PT,
                    custom.anchor,
                )
            } else {
                (inner_left, inner_top, 5)
            }
        } else {
            let anchor = slot.position;
            let (ax, ay) = hf_anchor_factors(anchor);
            (
                inner_left + inner_w * ax,
                inner_bottom + inner_h * (1.0 - ay),
                anchor,
            )
        };
        let (anchor_x, anchor_y) = hf_anchor_factors(anchor);
        let box_left = target_x - text_w_pt * anchor_x;
        let box_top = target_y + fs_pt * anchor_y;
        (box_left, box_top - ASCENT * fs_pt)
    };

    out.push_str(&format!(
        "{} {} {} rg\nBT\n0 Tr\n",
        f(color[0]),
        f(color[1]),
        f(color[2])
    ));
    if let Some(runs) = cid_runs {
        let mut pen_pt = 0.0_f32;
        for run in runs {
            let font_op = match run.kind {
                EncodedFontKind::Cid(font_idx) => {
                    format!("/F{} {} Tf\n", fontctx.cid[font_idx].key, f(fs_pt))
                }
                EncodedFontKind::Latin => format!("{} {} Tf\n", latin_font_token(&slot.family, weight, italic), f(fs_pt)),
            };
            out.push_str(&font_op);
            let run_faux = matches!(
                run.kind,
                EncodedFontKind::Cid(font_idx) if needs_faux_bold(weight, fontctx.cid[font_idx].weight)
            );
            push_text_render_mode(out, color, fs_pt, run_faux, false);
            out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(x_pt + pen_pt), f(y_pt)));
            out.push_str(&format!("<{}> Tj\n", hex(&run.bytes)));
            pen_pt += (run.width_1000 as f32 / 1000.0) * fs_pt;
        }
    } else {
        let font_op = if cid_primary.is_some() {
            format!("/F{} {} Tf\n", cid_primary.unwrap().key, f(fs_pt))
        } else {
            format!("{} {} Tf\n", latin_font_token(&slot.family, weight, italic), f(fs_pt))
        };
        out.push_str(&font_op);
        out.push_str(&format!("1 0 0 1 {} {} Tm\n", f(x_pt), f(y_pt)));
        out.push_str(&format!("<{}> Tj\n", hex(&bytes)));
    }
    out.push_str("ET\n");
}

/// Draw a single header/footer region into `out`.
fn draw_hf_region(
    snap: &Snapshot,
    fontctx: &FontCtx,
    spec: &HFSpec,
    page: u32,
    total: u32,
    _geo: &Geo,
    page_h_pt: f32,
    is_header: bool,
    out: &mut String,
) {
    for slot in spec.slots.iter() {
        draw_hf_slot(snap, fontctx, spec, slot, page, total, page_h_pt, is_header, out);
    }
}

fn resolve_page_watermark<'a>(snap: &'a Snapshot, page: u32) -> Option<&'a WatermarkSpec> {
    if !snap.per_page_watermark.is_empty() {
        let i = (page as usize).min(snap.per_page_watermark.len() - 1);
        snap.per_page_watermark[i].as_ref()
    } else {
        snap.config.static_watermark.as_ref()
    }
}

fn draw_watermark(
    snap: &Snapshot,
    fontctx: &FontCtx,
    page: u32,
    total: u32,
    page_h_pt: f32,
    layer: u8,
    out: &mut String,
    image_ids: &mut Vec<u32>,
) {
    let spec = match resolve_page_watermark(snap, page) {
        Some(spec) if spec.layer == layer => spec,
        _ => return,
    };
    let angle = spec.angle_deg.to_radians();
    let a = angle.cos();
    let b = angle.sin();
    let c = -b;
    let d = a;
    let start_x = spec.offset[0] * PX_TO_PT - snap.page_width_pt;
    let start_y = spec.offset[1] * PX_TO_PT - page_h_pt;
    let end_x = snap.page_width_pt * 2.0;
    let end_y = page_h_pt * 2.0;

    match spec.kind {
        0 => {
            let content = resolve_placeholders(&spec.text, page, total);
            let normalized = normalize_text_for_pdf(&content, false);
            if normalized.is_empty() {
                return;
            }
            let fs_pt = spec.font_size_px.max(1.0) * PX_TO_PT;
            let color = spec.color;
            let family = if spec.family.is_empty() { "Helvetica" } else { &spec.family };
            let cid_primary = select_cid_font(fontctx, family, spec.weight, spec.italic, &normalized);
            let (latin_bytes, text_w_pt, cid_runs) = if let Some(cf) = cid_primary {
                let primary_idx = (cf.key - 2) as usize;
                let runs = encode_cid_with_fallback(fontctx, primary_idx, spec.weight, spec.italic, &normalized, false);
                let width_1000: u32 = runs.iter().map(|run| run.width_1000).sum();
                (Vec::new(), (width_1000 as f32 / 1000.0) * fs_pt, Some(runs))
            } else {
                let bytes = encode_winansi(&normalized);
                let width = (text_width_units(&bytes) as f32 / 1000.0) * fs_pt;
                (bytes, width, None)
            };
            if text_w_pt <= 0.0 {
                return;
            }
            let step_x = (spec.spacing[0].max(24.0) * PX_TO_PT).max(text_w_pt * 0.5);
            let step_y = (spec.spacing[1].max(24.0) * PX_TO_PT).max(fs_pt * 1.5);

            out.push_str("q\n");
            if color[3] > 0.001 && color[3] < 0.999 {
                out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(color[3]))));
            }
            out.push_str(&format!("{} {} {} rg\n", f(color[0]), f(color[1]), f(color[2])));

            let mut y = start_y;
            while y <= end_y {
                let mut x = start_x;
                while x <= end_x {
                    out.push_str("BT\n0 Tr\n");
                    if let Some(runs) = &cid_runs {
                        let mut pen_pt = 0.0_f32;
                        for run in runs {
                            let font_op = match run.kind {
                                EncodedFontKind::Cid(font_idx) => {
                                    format!("/F{} {} Tf\n", fontctx.cid[font_idx].key, f(fs_pt))
                                }
                                EncodedFontKind::Latin => {
                                    format!("{} {} Tf\n", latin_font_token(&spec.family, spec.weight, spec.italic), f(fs_pt))
                                }
                            };
                            out.push_str(&font_op);
                            // Faux bold = fill + stroke, which composites the run
                            // twice; with a translucent watermark color that
                            // doubles the alpha and outlines each glyph. Keep the
                            // plain face unless the watermark is fully opaque.
                            let run_faux = color[3] >= 0.999 && matches!(
                                run.kind,
                                EncodedFontKind::Cid(font_idx)
                                    if needs_faux_bold(spec.weight, fontctx.cid[font_idx].weight)
                            );
                            push_text_render_mode(out, color, fs_pt, run_faux, false);
                            out.push_str(&format!(
                                "{} {} {} {} {} {} Tm\n",
                                f(a),
                                f(b),
                                f(c),
                                f(d),
                                f(x + pen_pt),
                                f(y)
                            ));
                            out.push_str(&format!("<{}> Tj\n", hex(&run.bytes)));
                            pen_pt += (run.width_1000 as f32 / 1000.0) * fs_pt;
                        }
                    } else {
                        out.push_str(&format!("{} {} Tf\n", latin_font_token(&spec.family, spec.weight, spec.italic), f(fs_pt)));
                        out.push_str(&format!(
                            "{} {} {} {} {} {} Tm\n",
                            f(a),
                            f(b),
                            f(c),
                            f(d),
                            f(x),
                            f(y)
                        ));
                        out.push_str(&format!("<{}> Tj\n", hex(&latin_bytes)));
                    }
                    out.push_str("ET\n");
                    x += step_x;
                }
                y += step_y;
            }
            out.push_str("Q\n");
        }
        1 => {
            if spec.image_width_px <= 0.0 || spec.image_height_px <= 0.0 {
                return;
            }
            if find_image(snap, spec.image_id).is_none() {
                return;
            }
            let draw_w_pt = spec.image_width_px.max(1.0) * PX_TO_PT;
            let draw_h_pt = spec.image_height_px.max(1.0) * PX_TO_PT;
            let step_x = (spec.spacing[0].max(24.0) * PX_TO_PT).max(draw_w_pt * 0.5);
            let step_y = (spec.spacing[1].max(24.0) * PX_TO_PT).max(draw_h_pt * 0.5);
            let opacity = spec.opacity.clamp(0.0, 1.0);

            out.push_str("q\n");
            if opacity > 0.001 && opacity < 0.999 {
                out.push_str(&format!("/{} gs\n", opacity_resource_name(opacity_key(opacity))));
            }
            let mut y = start_y;
            while y <= end_y {
                let mut x = start_x;
                while x <= end_x {
                    out.push_str(&format!(
                        "q {} {} {} {} {} {} cm /Im{} Do Q\n",
                        f(a * draw_w_pt),
                        f(b * draw_w_pt),
                        f(c * draw_h_pt),
                        f(d * draw_h_pt),
                        f(x),
                        f(y),
                        spec.image_id
                    ));
                    x += step_x;
                }
                y += step_y;
            }
            out.push_str("Q\n");
            if !image_ids.contains(&spec.image_id) {
                image_ids.push(spec.image_id);
            }
        }
        _ => {}
    }
}

fn draw_header_footer(
    snap: &Snapshot,
    fontctx: &FontCtx,
    page: u32,
    total: u32,
    geo: &Geo,
    page_h_pt: f32,
    out: &mut String,
) {
    // Resolve which HF applies to this page.
    let (header, footer) = if !snap.per_page_hf.is_empty() {
        // function-form: per-page resolved by JS
        let i = (page as usize).min(snap.per_page_hf.len() - 1);
        let hf = &snap.per_page_hf[i];
        (hf.header.as_ref(), hf.footer.as_ref())
    } else if let Some((h, f)) = &snap.config.static_hf {
        // object-form: same for every page
        (h.as_ref(), f.as_ref())
    } else {
        (None, None)
    };
    if let Some(h) = header {
        draw_hf_region(snap, fontctx, h, page, total, geo, page_h_pt, true, out);
    }
    if let Some(f) = footer {
        draw_hf_region(snap, fontctx, f, page, total, geo, page_h_pt, false, out);
    }
}

/// Build a ToUnicode CMap stream for a CID font, covering used gids.
fn build_tounicode(cf: &crate::font::CidFont) -> Vec<u8> {
    let used = cf.used_gids.borrow();
    let mut entries: Vec<(u16, u32)> = used
        .iter()
        .filter_map(|&gid| cf.actual_unicode_for_gid(gid).map(|cp| (cf.subset_gid(gid), cp)))
        .collect();
    entries.sort_by_key(|&(g, _)| g);

    let mut s = String::new();
    s.push_str("/CIDInit /ProcSet findresource begin\n12 dict begin\nbegincmap\n");
    s.push_str("/CIDSystemInfo << /Registry (Adobe) /Ordering (UCS) /Supplement 0 >> def\n");
    s.push_str("/CMapName /Adobe-Identity-UCS def\n/CMapType 2 def\n");
    s.push_str("1 begincodespacerange\n<0000> <FFFF>\nendcodespacerange\n");
    // bfchar in batches of <=100.
    let mut i = 0;
    while i < entries.len() {
        let chunk = (entries.len() - i).min(100);
        s.push_str(&format!("{} beginbfchar\n", chunk));
        for j in i..i + chunk {
            let (gid, cp) = entries[j];
            // ToUnicode values are UTF-16BE. Astral codepoints (> U+FFFF, e.g.
            // blackboard-bold 𝕏 U+1D54F) must be a surrogate pair, not a raw
            // 5-hex value, or text copy/search yields garbage for that glyph.
            if cp > 0xFFFF {
                let v = cp - 0x10000;
                let hi = 0xD800 + (v >> 10);
                let lo = 0xDC00 + (v & 0x3FF);
                s.push_str(&format!("<{:04X}> <{:04X}{:04X}>\n", gid, hi, lo));
            } else {
                s.push_str(&format!("<{:04X}> <{:04X}>\n", gid, cp));
            }
        }
        s.push_str("endbfchar\n");
        i += chunk;
    }
    s.push_str("endcmap\nCMapName currentdict /CMap defineresource pop\nend\nend\n");
    s.into_bytes()
}

/// Assemble the full PDF document from the snapshot and page plans.
pub fn build_pdf(
    snap: &Snapshot,
    pages: &[PagePlan],
    fontctx: &FontCtx,
    security: Option<&PdfSecurity>,
) -> Vec<u8> {
    DEBUG_LOG.with(|d| {
        d.borrow_mut().push_str("\n--- DEBUG LOG END ---\n");
    });
    let mut w = match security {
        Some(security) => PdfWriter::with_security(security.clone()),
        None => PdfWriter::new(),
    };
    if snap.config.pdf_a != 0 {
        w.header_version("1.7");
        if security.is_none() {
            w.set_file_id(crate::pdfa::deterministic_file_id(snap, pages.len() as u32));
        }
    } else {
        w.header();
    }
    if security.is_some() {
        w.reserve_encrypt_obj();
    }
    let compress = snap.config.compress;
    let mut deflate_scratch = if compress {
        Some(crate::deflate::DeflateScratch::new())
    } else {
        None
    };

    let catalog_id = w.alloc(1);
    let pages_id = w.alloc(1);
    let page_count = pages.len() as u32;
    let page_ids_first = w.alloc(page_count);
    let content_ids_first = w.alloc(page_count);
    let annotation_count = pages.iter().map(|page| page.links.len() as u32).sum::<u32>();
    let annotation_ids_first = if annotation_count > 0 {
        w.alloc(annotation_count)
    } else {
        0
    };
    let helvetica_first_id = w.alloc(4);
    let courier_first_id = w.alloc(4);
    let cid_count = fontctx.cid.len() as u32;
    // For each CID font: ToUnicode, FontFile2, FontDescriptor, CIDFont, Type0 = 5 objects.
    let cid_objs_first = w.alloc(cid_count * 5);
    let image_count = snap.images.len() as u32;
    let image_ids_first = w.alloc(image_count);
    let alpha_image_count = snap.images.iter().filter(|img| img.format == 2).count() as u32;
    let alpha_image_ids_first = w.alloc(alpha_image_count);
    let mut opacity_keys: std::collections::BTreeSet<u16> = snap
        .nodes
        .iter()
        .flat_map(|n| {
            let mut keys = Vec::new();
            if let Some(opacity) = n.opacity {
                let key = opacity_key(opacity);
                if key < 1000 {
                    keys.push(key);
                }
            }
            for shadow in &n.shadow {
                if shadow.blur.max(0.0) <= 0.01 {
                    // Solid (blur-free) shadow uses the base alpha directly.
                    let key = opacity_key(shadow.color[3]);
                    if key < 1000 && key > 0 {
                        keys.push(key);
                    }
                } else {
                    for (_, alpha_mul) in SHADOW_LAYERS {
                        let key = opacity_key(shadow.color[3] * alpha_mul);
                        if key < 1000 && key > 0 {
                            keys.push(key);
                        }
                    }
                }
            }
            if let Some(border) = &n.border {
                // Stroke alpha (border-color rgba) needs its own ExtGState; the
                // stroke op (RG/S) carries no alpha, so without this a faint
                // rgba() border renders fully opaque. Each side may differ.
                for side in border.c.iter() {
                    let key = opacity_key(side[3]);
                    if key < 1000 && key > 0 {
                        keys.push(key);
                    }
                }
            }
            keys
        })
        .collect();
    if let Some(watermark) = &snap.config.static_watermark {
        let opacity = if watermark.kind == 0 {
            watermark.color[3]
        } else {
            watermark.opacity
        };
        let key = opacity_key(opacity);
        if key < 1000 && key > 0 {
            opacity_keys.insert(key);
        }
    }
    for watermark in &snap.per_page_watermark {
        if let Some(watermark) = watermark {
            let opacity = if watermark.kind == 0 {
                watermark.color[3]
            } else {
                watermark.opacity
            };
            let key = opacity_key(opacity);
            if key < 1000 && key > 0 {
                opacity_keys.insert(key);
            }
        }
    }
    let opacity_count = opacity_keys.len() as u32;
    let opacity_first_id = w.alloc(opacity_count);
    // v16: Info dictionary object (only when metadata was provided).
    let info_id = snap.config.metadata.as_ref().map(|_| w.alloc(1));

    // Image XObjects.
    let mut image_obj_for: std::collections::HashMap<u32, u32> = std::collections::HashMap::new();
    let mut next_alpha_image_id = alpha_image_ids_first;
    for (i, img) in snap.images.iter().enumerate() {
        let oid = image_ids_first + i as u32;
        image_obj_for.insert(img.id, oid);
        if img.format == 2 {
            let alpha_oid = next_alpha_image_id;
            next_alpha_image_id += 1;
            let mut rgb = Vec::with_capacity((img.width as usize) * (img.height as usize) * 3);
            let mut alpha = Vec::with_capacity((img.width as usize) * (img.height as usize));
            for px in img.bytes.chunks_exact(4) {
                rgb.push(px[0]);
                rgb.push(px[1]);
                rgb.push(px[2]);
                alpha.push(px[3]);
            }
            let alpha_dict = format!(
                " /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceGray /BitsPerComponent 8",
                img.width, img.height
            );
            let alpha_data = if compress {
                crate::deflate::zlib_deflate(&alpha)
            } else {
                crate::pdf::zlib_store(&alpha)
            };
            if compress {
                w.stream_compressed(alpha_oid, &alpha_dict, &alpha_data);
            } else {
                w.stream(alpha_oid, &format!("{} /Filter /FlateDecode", alpha_dict), &alpha_data);
            }
            let dict = format!(
                " /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /SMask {} 0 R",
                img.width, img.height, alpha_oid
            );
            let rgb_data = if compress {
                crate::deflate::zlib_deflate(&rgb)
            } else {
                crate::pdf::zlib_store(&rgb)
            };
            if compress {
                w.stream_compressed(oid, &dict, &rgb_data);
            } else {
                w.stream(oid, &format!("{} /Filter /FlateDecode", dict), &rgb_data);
            }
        } else if img.format == 1 {
            // Raw RGB888, lossless. Embed FlateDecode to avoid the JPEG
            // color/chroma loss that flat fills and line-art icons suffer.
            let dict = format!(
                " /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8",
                img.width, img.height
            );
            let data = if compress {
                crate::deflate::zlib_deflate(&img.bytes)
            } else {
                crate::pdf::zlib_store(&img.bytes)
            };
            if compress {
                w.stream_compressed(oid, &dict, &data);
            } else {
                w.stream(oid, &format!("{} /Filter /FlateDecode", dict), &data);
            }
        } else {
            // JPEG (DCTDecode) - already compressed, embed as-is.
            let dict = format!(
                " /Type /XObject /Subtype /Image /Width {} /Height {} /ColorSpace /DeviceRGB /BitsPerComponent 8 /Filter /DCTDecode",
                img.width, img.height
            );
            w.stream(oid, &dict, &img.bytes);
        }
    }

    // Helvetica (Base14, not embedded).
    w.indirect(
        helvetica_first_id,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        helvetica_first_id + 1,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Bold /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        helvetica_first_id + 2,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-Oblique /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        helvetica_first_id + 3,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica-BoldOblique /Encoding /WinAnsiEncoding >>",
    );

    // Courier (Base14 monospace, not embedded).
    w.indirect(
        courier_first_id,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        courier_first_id + 1,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier-Bold /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        courier_first_id + 2,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier-Oblique /Encoding /WinAnsiEncoding >>",
    );
    w.indirect(
        courier_first_id + 3,
        "<< /Type /Font /Subtype /Type1 /BaseFont /Courier-BoldOblique /Encoding /WinAnsiEncoding >>",
    );

    // CID fonts (Type0 + CIDFontType2 + FontDescriptor + FontFile2 + ToUnicode).
    let mut cid_type0_ids: Vec<u32> = Vec::with_capacity(fontctx.cid.len());
    for (i, cf) in fontctx.cid.iter().enumerate() {
        let base = cid_objs_first + (i as u32) * 5;
        let tounicode_id = base;
        let fontfile_id = base + 1;
        let descriptor_id = base + 2;
        let cidfont_id = base + 3;
        let type0_id = base + 4;
        cid_type0_ids.push(type0_id);

        // ToUnicode
        let tu = build_tounicode(cf);
        if compress {
            let tu_comp = crate::deflate::zlib_deflate(&tu);
            w.stream_compressed(tounicode_id, " /Type /CMap /N 1", &tu_comp);
        } else {
            w.stream(tounicode_id, " /Type /CMap /N 1", &tu);
        }

        // FontFile2
        let used: Vec<u16> = cf.used_gids.borrow().iter().copied().collect();
        let embed = cf.ttf.embed_bytes(&used);
        if compress {
            let ff2_comp = crate::deflate::zlib_deflate(&embed);
            // Length1 is the original (uncompressed) TTF length per PDF spec.
            let ff2_extra = format!(" /Length1 {}", embed.len());
            w.stream_compressed(fontfile_id, &ff2_extra, &ff2_comp);
        } else {
            let ff2_extra = format!(" /Length1 {}", embed.len());
            w.stream(fontfile_id, &ff2_extra, &embed);
        }

        let bbox = cf.ttf.bbox_1000();
        let ascent = cf.ttf.ascent_1000();
        let descent = cf.ttf.descent_1000();
        let flags = 4; // Symbolic
        let fontname = format!("CidFont{}", cf.key);

        // FontDescriptor
        let fd = format!(
            "<< /Type /FontDescriptor /FontName /{} /Flags {} /FontBBox [{} {} {} {}] /ItalicAngle 0 /Ascent {} /Descent {} /CapHeight {} /StemV 80 /FontFile2 {} 0 R >>",
            fontname, flags,
            bbox[0], bbox[1], bbox[2], bbox[3],
            ascent, descent, ascent, fontfile_id
        );
        w.indirect(descriptor_id, &fd);

        // W array: widths for used gids (1/1000 em).
        let mut w_entries: Vec<(u16, u32)> = used
            .iter()
            .map(|&g| (cf.subset_gid(g), cf.ttf.width_1000(g)))
            .collect();
        w_entries.sort_by_key(|&(g, _)| g);
        let mut w_str = String::from("/W [");
        for (gid, width) in w_entries.iter() {
            w_str.push_str(&format!(" {} [{}]", gid, width));
        }
        w_str.push_str(" ] ");

        // CIDFontType2
        let cid_dict = format!(
            "<< /Type /Font /Subtype /CIDFontType2 /BaseFont /{} /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >> /FontDescriptor {} 0 R /CIDToGIDMap /Identity /DW 1000 {} >>",
            fontname, descriptor_id, w_str
        );
        w.indirect(cidfont_id, &cid_dict);

        // Type0
        let type0_dict = format!(
            "<< /Type /Font /Subtype /Type0 /BaseFont /{} /Encoding /Identity-H /DescendantFonts [ {} 0 R ] /ToUnicode {} 0 R >>",
            fontname, cidfont_id, tounicode_id
        );
        w.indirect(type0_id, &type0_dict);
    }

    // ExtGState resources for node opacity.
    let mut opacity_obj_for: std::collections::BTreeMap<u16, u32> = std::collections::BTreeMap::new();
    for (i, key) in opacity_keys.iter().enumerate() {
        let oid = opacity_first_id + i as u32;
        opacity_obj_for.insert(*key, oid);
        let alpha = (*key as f32) / 1000.0;
        let body = format!("<< /Type /ExtGState /ca {} /CA {} >>", f(alpha), f(alpha));
        w.indirect(oid, &body);
    }

    let form_placements = collect_form_placements(snap, pages);
    let acroform_id = if form_placements.is_empty() {
        None
    } else {
        Some(w.alloc(1))
    };
    let mut page_annots: Vec<Vec<u32>> = vec![Vec::new(); page_count as usize];
    let mut top_level_field_ids: Vec<u32> = Vec::new();
    let mut radio_groups: std::collections::BTreeMap<String, Vec<FormPlacement>> =
        std::collections::BTreeMap::new();

    for placement in form_placements {
        match placement.field.interactive_kind {
            FORM_INTERACTIVE_RADIO => {
                let group_key = if placement.field.name.trim().is_empty() {
                    format!("__radio_{}", placement.field.id)
                } else {
                    placement.field.name.clone()
                };
                radio_groups.entry(group_key).or_default().push(placement);
            }
            FORM_INTERACTIVE_CHECKBOX => {
                let off_id = w.alloc(1);
                let on_id = w.alloc(1);
                let widget_id = w.alloc(1);
                let (_, _, w_pt, h_pt) = placement.rect;
                w.stream(off_id, &format!(" /Type /XObject /Subtype /Form /BBox [0 0 {} {}]", f(w_pt), f(h_pt)), &checkbox_appearance_stream(w_pt, h_pt, false));
                w.stream(on_id, &format!(" /Type /XObject /Subtype /Form /BBox [0 0 {} {}]", f(w_pt), f(h_pt)), &checkbox_appearance_stream(w_pt, h_pt, true));
                let field_name = pdf_text_string(&form_field_name(&placement.field));
                let (x, bottom, width, height) = placement.rect;
                let state = if placement.field.checked { "/Yes" } else { "/Off" };
                let flags = button_flags_for_field(&placement.field, false);
                let body = format!(
                    "<< /Type /Annot /Subtype /Widget /FT /Btn /T {name} /Rect [{x} {y} {r} {t}] /F 4 /Ff {flags} /P {page} 0 R /V {state} /AS {state} /MK << /BC [0 0 0] /BG [1 1 1] >> /BS << /W 1 /S /S >> /AP << /N << /Off {off} 0 R /Yes {on} 0 R >> >> >>",
                    name = field_name,
                    x = f(x),
                    y = f(bottom),
                    r = f(x + width),
                    t = f(bottom + height),
                    flags = flags,
                    page = page_ids_first + placement.page,
                    state = state,
                    off = off_id,
                    on = on_id,
                );
                w.indirect(widget_id, &body);
                page_annots[placement.page as usize].push(widget_id);
                top_level_field_ids.push(widget_id);
            }
            FORM_INTERACTIVE_TEXT => {
                let widget_id = w.alloc(1);
                let field_name = pdf_text_string(&form_field_name(&placement.field));
                let field_value = pdf_text_string(&placement.field.value);
                let default_value = pdf_text_string(&placement.field.default_value);
                let placeholder = if placement.field.placeholder.is_empty() {
                    String::new()
                } else {
                    format!(" /TU {}", pdf_text_string(&placement.field.placeholder))
                };
                let flags = form_flags_for_field(&placement.field);
                let q = acro_quadding(placement.field.text_align);
                let (x, bottom, width, height) = inset_form_rect(placement.rect, &placement.field);
                let body = format!(
                    "<< /Type /Annot /Subtype /Widget /FT /Tx /T {name} /Rect [{x} {y} {r} {t}] /F 4 /Ff {flags} /P {page} 0 R /DA (/Helv 10 Tf 0 g) /Q {q} /BS << /W 0 >> /MK << >> /V {value} /DV {default}{placeholder} >>",
                    name = field_name,
                    x = f(x),
                    y = f(bottom),
                    r = f(x + width),
                    t = f(bottom + height),
                    flags = flags,
                    page = page_ids_first + placement.page,
                    q = q,
                    value = field_value,
                    default = default_value,
                    placeholder = placeholder,
                );
                w.indirect(widget_id, &body);
                page_annots[placement.page as usize].push(widget_id);
                top_level_field_ids.push(widget_id);
            }
            FORM_INTERACTIVE_CHOICE => {
                let widget_id = w.alloc(1);
                let field_name = pdf_text_string(&form_field_name(&placement.field));
                let selected_values: Vec<String> = placement
                    .field
                    .options
                    .iter()
                    .filter(|option| option.selected)
                    .map(|option| pdf_text_string(&option.value))
                    .collect();
                let value = if placement.field.multiple {
                    format!("[{}]", selected_values.join(" "))
                } else if let Some(first) = selected_values.first() {
                    first.clone()
                } else {
                    pdf_text_string(&placement.field.value)
                };
                let default_value = if placement.field.default_value.is_empty() {
                    value.clone()
                } else {
                    pdf_text_string(&placement.field.default_value)
                };
                let opt = placement
                    .field
                    .options
                    .iter()
                    .map(|option| {
                        format!(
                            "[{} {}]",
                            pdf_text_string(&option.value),
                            pdf_text_string(&option.label)
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(" ");
                let flags = form_flags_for_field(&placement.field);
                let q = acro_quadding(placement.field.text_align);
                let (x, bottom, width, height) = inset_form_rect(placement.rect, &placement.field);
                let body = format!(
                    "<< /Type /Annot /Subtype /Widget /FT /Ch /T {name} /Rect [{x} {y} {r} {t}] /F 4 /Ff {flags} /P {page} 0 R /DA (/Helv 10 Tf 0 g) /Q {q} /BS << /W 0 >> /MK << >> /Opt [{opt}] /V {value} /DV {default} >>",
                    name = field_name,
                    x = f(x),
                    y = f(bottom),
                    r = f(x + width),
                    t = f(bottom + height),
                    flags = flags,
                    page = page_ids_first + placement.page,
                    q = q,
                    opt = opt,
                    value = value,
                    default = default_value,
                );
                w.indirect(widget_id, &body);
                page_annots[placement.page as usize].push(widget_id);
                top_level_field_ids.push(widget_id);
            }
            _ => {
                let _ = placement.field.kind == FORM_KIND_TEXT
                    || placement.field.kind == FORM_KIND_TEXTAREA
                    || placement.field.kind == FORM_KIND_SELECT
                    || placement.field.kind == FORM_KIND_CHECKBOX
                    || placement.field.kind == FORM_KIND_DATE_TIME;
            }
        }
    }

    for (_group_key, members) in radio_groups.iter() {
        if members.is_empty() {
            continue;
        }
        let parent_id = w.alloc(1);
        let mut kids = String::new();
        let mut selected_name = String::from("/Off");
        for member in members {
            let off_id = w.alloc(1);
            let on_id = w.alloc(1);
            let widget_id = w.alloc(1);
            let (_, _, w_pt, h_pt) = member.rect;
            w.stream(off_id, &format!(" /Type /XObject /Subtype /Form /BBox [0 0 {} {}]", f(w_pt), f(h_pt)), &radio_appearance_stream(w_pt, h_pt, false));
            w.stream(on_id, &format!(" /Type /XObject /Subtype /Form /BBox [0 0 {} {}]", f(w_pt), f(h_pt)), &radio_appearance_stream(w_pt, h_pt, true));
            let on_state_name = pdf_name_token(&format!("R{}", member.field.id));
            let state = if member.field.checked {
                selected_name = format!("/{}", on_state_name);
                format!("/{}", on_state_name)
            } else {
                String::from("/Off")
            };
            let (x, bottom, width, height) = member.rect;
            let body = format!(
                "<< /Type /Annot /Subtype /Widget /Parent {parent} 0 R /Rect [{x} {y} {r} {t}] /F 4 /P {page} 0 R /MK << /BC [0 0 0] /BG [1 1 1] >> /BS << /W 1 /S /S >> /AP << /N << /Off {off} 0 R /{on_state} {on} 0 R >> >> /AS {state} >>",
                parent = parent_id,
                x = f(x),
                y = f(bottom),
                r = f(x + width),
                t = f(bottom + height),
                page = page_ids_first + member.page,
                off = off_id,
                on_state = on_state_name,
                on = on_id,
                state = state,
            );
            w.indirect(widget_id, &body);
            kids.push_str(&format!("{} 0 R ", widget_id));
            page_annots[member.page as usize].push(widget_id);
        }
        let parent_field = &members[0].field;
        let parent_name = pdf_text_string(&form_field_name(parent_field));
        let flags = button_flags_for_field(parent_field, true);
        let body = format!(
            "<< /FT /Btn /T {name} /Ff {flags} /Kids [{}] /V {} >>",
            kids.trim(),
            selected_name,
            name = parent_name,
            flags = flags,
        );
        w.indirect(parent_id, &body);
        top_level_field_ids.push(parent_id);
    }

    if let Some(acroform_id) = acroform_id {
        let fields = top_level_field_ids
            .iter()
            .map(|id| format!("{} 0 R", id))
            .collect::<Vec<_>>()
            .join(" ");
        let body = format!(
            "<< /Fields [{}] /NeedAppearances true /DR << /Font << /Helv {} 0 R >> >> /DA (/Helv 10 Tf 0 g) >>",
            fields,
            helvetica_first_id,
        );
        w.indirect(acroform_id, &body);
    }

    // Content streams.
    for (i, p) in pages.iter().enumerate() {
        let cid = content_ids_first + i as u32;
        if let Some(scratch) = deflate_scratch.as_mut() {
            let comp = crate::deflate::zlib_deflate_with(p.content.as_bytes(), scratch);
            w.stream_compressed(cid, "", &comp);
        } else {
            w.stream(cid, "", p.content.as_bytes());
        }
    }

    // Page objects.
    let mut font_dict = format!(
        "/Font << /F1 {} 0 R /F1B {} 0 R /F1I {} 0 R /F1BI {} 0 R /FC {} 0 R /FCB {} 0 R /FCI {} 0 R /FCBI {} 0 R",
        helvetica_first_id,
        helvetica_first_id + 1,
        helvetica_first_id + 2,
        helvetica_first_id + 3,
        courier_first_id,
        courier_first_id + 1,
        courier_first_id + 2,
        courier_first_id + 3
    );
    for (j, type0_id) in cid_type0_ids.iter().enumerate() {
        let key = 2 + j as u32;
        font_dict.push_str(&format!(" /F{} {} 0 R", key, type0_id));
    }
    font_dict.push_str(" >> ");
    let mut extgstate = String::new();
    if !opacity_obj_for.is_empty() {
        extgstate.push_str("/ExtGState << ");
        for (key, oid) in opacity_obj_for.iter() {
            extgstate.push_str(&format!("/{} {} 0 R ", opacity_resource_name(*key), oid));
        }
        extgstate.push_str(">> ");
    }

    let mut kids = String::new();
    let mut next_annotation_id = annotation_ids_first;
    for i in 0..page_count {
        let pid = page_ids_first + i;
        let cid = content_ids_first + i;
        let p = &pages[i as usize];
        let mut xobj = String::new();
        if !p.image_ids.is_empty() {
            xobj.push_str("/XObject << ");
            for id in p.image_ids.iter() {
                if let Some(&oid) = image_obj_for.get(id) {
                    xobj.push_str(&format!("/Im{} {} 0 R ", id, oid));
                }
            }
            xobj.push_str(">> ");
        }
        let media_w = p.media_w.unwrap_or(snap.page_width_pt);
        let media_h = p.media_h.unwrap_or(snap.page_height_pt);
        let mut annots = String::new();
        if !p.links.is_empty() {
            annots.push_str("/Annots [");
            for link in p.links.iter() {
                let annotation_id = next_annotation_id;
                next_annotation_id += 1;
                let rect = link.rect;
                let uri = w.hex_string(annotation_id, link.href.as_bytes());
                let annotation = format!(
                    "<< /Type /Annot /Subtype /Link /Rect [{} {} {} {}] /Border [0 0 0] /A << /S /URI /URI {} >> >>",
                    f(rect[0]), f(rect[1]), f(rect[2]), f(rect[3]), uri
                );
                w.indirect(annotation_id, &annotation);
                annots.push_str(&format!("{} 0 R ", annotation_id));
            }
            annots.push_str("] ");
        }
        let struct_parents_entry = if snap.config.tagged {
            format!(" /StructParents {} /Tabs /S", i)
        } else {
            String::new()
        };
        let body = format!(
            "<< /Type /Page /Parent {pages} 0 R /MediaBox [0 0 {pw} {ph}] /Resources << {font}{xobj}{extgstate}>> /Contents {cid} 0 R{annots}{sp} >>",
            pages = pages_id,
            pw = f(media_w),
            ph = f(media_h),
            font = font_dict,
            xobj = xobj,
            extgstate = extgstate,
            cid = cid,
            annots = {
                // Merge hyperlink annotations (from `annots`) and form-field
                // widgets (`page_annots`) into a single /Annots array.
                let mut s = annots;
                let fa = page_annots[i as usize]
                    .iter()
                    .map(|id| format!("{} 0 R", id))
                    .collect::<Vec<_>>();
                if !fa.is_empty() {
                    if s.is_empty() {
                        s = format!("/Annots [{}]", fa.join(" "));
                    } else {
                        let inner = s.trim().trim_start_matches("/Annots [").trim_end_matches(']');
                        s = format!("/Annots [{} {}]", inner, fa.join(" "));
                    }
                }
                if s.is_empty() {
                    String::new()
                } else {
                    format!(" {}", s)
                }
            },
            sp = struct_parents_entry,
        );
        w.indirect(pid, &body);
        crate::emit_render_progress(i + 1, page_count);
        kids.push_str(&format!("{} 0 R ", pid));
    }

    w.indirect(
        pages_id,
        &format!(
            "<< /Type /Pages /Kids [ {} ] /Count {} >>",
            kids.trim(),
            page_count
        ),
    );

    let struct_root_id = if snap.config.tagged {
        let page_leaves: Vec<Vec<crate::tagged::MarkedLeaf>> =
            pages.iter().map(|p| p.marked_leaves.clone()).collect();
        Some(crate::tagged::emit_struct_tree(&mut w, page_ids_first, &page_leaves))
    } else {
        None
    };

    let pdfa_ids = if snap.config.pdf_a != 0 {
        Some(crate::pdfa::emit_pdfa_objects(&mut w, snap, compress))
    } else {
        None
    };

    let mut catalog_extra = String::new();
    if let Some(acroform_id) = acroform_id {
        catalog_extra.push_str(&format!(" /AcroForm {} 0 R", acroform_id));
    }
    if let Some(sr_id) = struct_root_id {
        catalog_extra.push_str(&format!(
            " /MarkInfo << /Marked true >> /StructTreeRoot {} 0 R /ViewerPreferences << /DisplayDocTitle true >>",
            sr_id
        ));
    }
    if !snap.config.doc_lang.is_empty() {
        let lang_bytes = crate::tagged::encode_utf16be_bom(&snap.config.doc_lang);
        catalog_extra.push_str(&format!(" /Lang {}", w.hex_string(catalog_id, &lang_bytes)));
    }
    if let Some((meta_id, oi_id)) = pdfa_ids {
        catalog_extra.push_str(&format!(
            " /Metadata {} 0 R /OutputIntents [{} 0 R]",
            meta_id, oi_id
        ));
    }

    w.indirect(
        catalog_id,
        &format!("<< /Type /Catalog /Pages {} 0 R{} >>", pages_id, catalog_extra),
    );

    if let (Some(info_id), Some(m)) = (info_id, snap.config.metadata.as_ref()) {
        let body = format!(
            "<<{}{}{}{}{}{}{}{} >>",
            info_entry(&w, info_id, "Title", &m.title),
            info_entry(&w, info_id, "Author", &m.author),
            info_entry(&w, info_id, "Subject", &m.subject),
            info_entry(&w, info_id, "Keywords", &m.keywords),
            info_entry(&w, info_id, "Creator", &m.creator),
            info_entry(&w, info_id, "Producer", &m.producer),
            info_entry(&w, info_id, "CreationDate", &m.creation_date),
            info_entry(&w, info_id, "ModDate", &m.mod_date)
        );
        w.indirect(info_id, &body);
    }

    w.write_encrypt_obj();
    w.finish(catalog_id, info_id);
    w.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::{
        faux_bold_stroke_pt, image_draw_rect_pt, needs_faux_bold, push_text_render_mode, PX_TO_PT,
    };
    use crate::snapshot::{Image, ImageRef, Node};

    fn image_node(image: ImageRef) -> Node {
        Node {
            id: 0,
            parent: -1,
            kind: 2,
            x: 0.0,
            y: 0.0,
            w: 0.0,
            h: 0.0,
            flags: 0,
            bg: None,
            border: None,
            shadow: Vec::new(),
            radius: None,
            overflow_hidden: false,
            opacity: None,
            font: None,
            image: Some(image),
            render_mode: 0,
            division_disable: false,
            page_break: false,
            href: None,
            text: None,
            lines: Vec::new(),
            ext: None,
        }
    }

    #[test]
    fn image_draw_rect_honors_cover_top_left_position() {
        let node = image_node(ImageRef {
            id: 1,
            object_fit: 2,
            object_position_x_pct: 0.0,
            object_position_x_offset_px: 0.0,
            object_position_y_pct: 0.0,
            object_position_y_offset_px: 0.0,
        });
        let image = Image {
            id: 1,
            width: 100,
            height: 50,
            format: 0,
            bytes: Vec::new(),
        };

        let (x, y, w, h) = image_draw_rect_pt(&node, &image, 10.0, 20.0, 60.0, 60.0);

        assert!((x - 10.0).abs() < 0.01);
        // cover makes the drawn image 60pt tall, i.e. exactly the box height, so
        // `top` aligns the image's bottom edge with the box bottom (20pt).
        assert!((y - 20.0).abs() < 0.01);
        assert!((w - 120.0).abs() < 0.01);
        assert!((h - 60.0).abs() < 0.01);
    }

    #[test]
    fn image_draw_rect_honors_right_bottom_offsets() {
        let node = image_node(ImageRef {
            id: 1,
            object_fit: 3,
            object_position_x_pct: 1.0,
            object_position_x_offset_px: -10.0,
            object_position_y_pct: 1.0,
            object_position_y_offset_px: -8.0,
        });
        let image = Image {
            id: 1,
            width: 40,
            height: 20,
            format: 0,
            bytes: Vec::new(),
        };

        let (x, y, w, h) = image_draw_rect_pt(&node, &image, 10.0, 20.0, 100.0, 80.0);

        assert!((w - 40.0 * PX_TO_PT).abs() < 0.01);
        assert!((h - 20.0 * PX_TO_PT).abs() < 0.01);
        assert!((x - (10.0 + 100.0 - w - 10.0 * PX_TO_PT)).abs() < 0.01);
        assert!((y - (20.0 + 8.0 * PX_TO_PT)).abs() < 0.01);
    }

    #[test]
    fn faux_bold_only_for_bold_request_against_non_bold_face() {
        assert!(needs_faux_bold(700, 400));
        assert!(needs_faux_bold(700, 500));
        assert!(!needs_faux_bold(700, 700));
        assert!(!needs_faux_bold(400, 400));
        // A bold face is never emboldened further, even for a normal request.
        assert!(!needs_faux_bold(400, 700));
    }

    #[test]
    fn faux_bold_stroke_matches_skia_heuristic() {
        // <=9pt uses size/24, >=36pt uses size/32; interpolated in between.
        assert!((faux_bold_stroke_pt(9.0) - 9.0 / 24.0).abs() < 1e-6);
        assert!((faux_bold_stroke_pt(36.0) - 36.0 / 32.0).abs() < 1e-6);
        let mid = faux_bold_stroke_pt(24.0);
        // Absolute width grows with the font size...
        assert!(mid > faux_bold_stroke_pt(9.0));
        assert!(mid < faux_bold_stroke_pt(36.0));
        // ...while the width/size ratio falls toward 1/32 on the way up.
        assert!(mid / 24.0 > 1.0 / 32.0);
        assert!((faux_bold_stroke_pt(9.0) / 9.0 - 1.0 / 24.0).abs() < 1e-6);
        assert!((faux_bold_stroke_pt(36.0) / 36.0 - 1.0 / 32.0).abs() < 1e-6);
    }

    #[test]
    fn push_text_render_mode_emits_stroke_only_when_needed() {
        let color = [0.1, 0.2, 0.3, 1.0];
        let mut out = String::new();
        push_text_render_mode(&mut out, color, 12.0, true, false);
        assert!(out.contains("0.1 0.2 0.3 RG"));
        assert!(out.contains("2 Tr"));

        out.clear();
        push_text_render_mode(&mut out, color, 12.0, true, true);
        assert!(out.contains("3 Tr"));
        assert!(!out.contains("2 Tr"));

        out.clear();
        push_text_render_mode(&mut out, color, 12.0, false, false);
        assert_eq!(out, "0 Tr\n");
    }

    fn test_snapshot(nodes: Vec<Node>, content_h_px: f32) -> crate::snapshot::Snapshot {
        use crate::snapshot::{Config, Snapshot, FIXED_MODE_REPEAT, REPEAT_TABLE_THEAD};
        Snapshot {
            page_width_pt: 595.28,
            page_height_pt: content_h_px * PX_TO_PT,
            margin_top: 0.0,
            margin_right: 0.0,
            margin_bottom: 0.0,
            margin_left: 0.0,
            config: Config {
                precision: 2,
                pagination: 1,
                single_page: false,
                background: None,
                header_h_px: 0.0,
                footer_h_px: 0.0,
                static_hf: None,
                compress: false,
                static_watermark: None,
                metadata: None,
                tagged: false,
                pdf_a: 0,
                doc_lang: String::new(),
                repeat_table_flags: REPEAT_TABLE_THEAD,
                fixed_element_mode: FIXED_MODE_REPEAT,
                page_rules: Vec::new(),
            },
            fonts: Vec::new(),
            per_page_hf: Vec::new(),
            per_page_watermark: Vec::new(),
            nodes,
            form_fields: Vec::new(),
            images: Vec::new(),
        }
    }

    fn box_node(id: u32, parent: i32, y: f32, h: f32, ext: Option<crate::snapshot::NodeExt>) -> Node {
        Node {
            id,
            parent,
            kind: 0,
            x: 0.0,
            y,
            w: 400.0,
            h,
            flags: 0,
            bg: None,
            border: None,
            shadow: Vec::new(),
            radius: None,
            overflow_hidden: false,
            opacity: None,
            font: None,
            image: None,
            render_mode: 0,
            division_disable: false,
            page_break: false,
            href: None,
            text: None,
            lines: Vec::new(),
            ext,
        }
    }

    fn text_node_lines(
        id: u32,
        parent: i32,
        y: f32,
        line_h: f32,
        count: usize,
        ext: Option<crate::snapshot::NodeExt>,
    ) -> Node {
        use crate::snapshot::Line;
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let ly = y + i as f32 * line_h;
            lines.push(Line {
                x: 0.0,
                y: ly,
                w: 300.0,
                h: line_h,
                start: i as u32,
                end: (i + 1) as u32,
                page: 0,
                draw_y: ly,
            });
        }
        Node {
            id,
            parent,
            kind: 1,
            x: 0.0,
            y,
            w: 300.0,
            h: line_h * count as f32,
            flags: 0,
            bg: None,
            border: None,
            shadow: Vec::new(),
            radius: None,
            overflow_hidden: false,
            opacity: None,
            font: None,
            image: None,
            render_mode: 0,
            division_disable: false,
            page_break: false,
            href: None,
            text: Some("x".repeat(count)),
            lines,
            ext,
        }
    }

    #[test]
    fn break_after_avoid_keeps_heading_with_next_paragraph() {
        use crate::snapshot::{NodeExt, BREAK_AVOID};
        // Page height = 100px. Heading at y=75..95 (fits on page 0),
        // next paragraph at y=95..135 (2 lines of 20px). Heading must move to page 1.
        let heading = box_node(
            0,
            -1,
            75.0,
            20.0,
            Some(NodeExt {
                break_after: BREAK_AVOID,
                ..NodeExt::default()
            }),
        );
        let para_box = box_node(1, -1, 95.0, 40.0, None);
        let para_txt = text_node_lines(2, 1, 95.0, 20.0, 2, None);
        let mut snap = test_snapshot(vec![heading, para_box, para_txt], 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 2);
        assert!((snap.nodes[0].y - 100.0).abs() < 0.5);
        assert_eq!(snap.nodes[2].lines[0].page, 1);
    }

    #[test]
    fn break_after_page_pushes_following_block_to_next_page() {
        use crate::snapshot::{NodeExt, BREAK_PAGE};
        let b1 = box_node(
            0,
            -1,
            10.0,
            20.0,
            Some(NodeExt {
                break_after: BREAK_PAGE,
                ..NodeExt::default()
            }),
        );
        let b2 = box_node(1, -1, 35.0, 20.0, None);
        let mut snap = test_snapshot(vec![b1, b2], 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 2);
        assert!((snap.nodes[0].y - 10.0).abs() < 0.5);
        assert!((snap.nodes[1].y - 100.0).abs() < 0.5);
    }

    #[test]
    fn orphans_pushes_whole_paragraph_when_too_few_lines_fit_at_page_bottom() {
        use crate::snapshot::NodeExt;
        // Page height = 100px. 4 lines x 20px starting at y=75 -> only 1 line fits on page 0.
        // With orphans = 2, all 4 lines must move to page 1.
        let p = text_node_lines(
            0,
            -1,
            75.0,
            20.0,
            4,
            Some(NodeExt {
                orphans: 2,
                widows: 2,
                ..NodeExt::default()
            }),
        );
        let mut snap = test_snapshot(vec![p], 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 2);
        assert!(snap.nodes[0].lines.iter().all(|l| l.page == 1));
    }

    #[test]
    fn widows_pulls_lines_to_next_page_without_violating_orphans() {
        use crate::snapshot::NodeExt;
        // Page height = 100px. 4 lines x 20px starting at y=35 -> lines 0,1,2 on page 0 (35..95),
        // line 3 straddles -> snaps to page 1 (only 1 line on page 1 < widows=2).
        // Pulling 1 line leaves 2 lines on page 0 (>= orphans=2) and 2 lines on page 1 (>= widows=2).
        let p = text_node_lines(
            0,
            -1,
            35.0,
            20.0,
            4,
            Some(NodeExt {
                orphans: 2,
                widows: 2,
                ..NodeExt::default()
            }),
        );
        let mut snap = test_snapshot(vec![p], 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 2);
        let pages: Vec<u32> = snap.nodes[0].lines.iter().map(|l| l.page).collect();
        assert_eq!(pages, vec![0, 0, 1, 1]);
    }

    #[test]
    fn repeating_thead_reserves_space_and_renders_on_continuation_page() {
        use crate::snapshot::{
            Font, NodeExt, TABLE_ROLE_TABLE, TABLE_ROLE_TBODY, TABLE_ROLE_THEAD, TABLE_ROLE_TR,
        };
        let font = Font {
            family: "Helvetica".to_string(),
            size_px: 12.0,
            weight: 400,
            italic: 0,
            color: [0.0, 0.0, 0.0, 1.0],
            line_height_px: 16.0,
            align: 0,
            letter_spacing_px: 0.0,
            word_spacing_px: 0.0,
            preserve_whitespace: false,
            decoration_line_mask: 0,
            decoration_thickness_px: 0.0,
        };
        // Page height = 100px. Table: thead=20px (y=0..20), 5 body rows x 25px (y=20..145).
        // Row 3 starts at y=95 -> with division_disable moves to page 1 (y=100),
        // then repeating thead reserves 20px at top of page 1 -> row 3 moves to y=120.
        let mut nodes = Vec::new();
        nodes.push(box_node(
            0,
            -1,
            0.0,
            145.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_TABLE,
                ..NodeExt::default()
            }),
        ));
        nodes.push(box_node(
            1,
            0,
            0.0,
            20.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_THEAD,
                ..NodeExt::default()
            }),
        ));
        let mut th_txt = text_node_lines(2, 1, 2.0, 16.0, 1, None);
        th_txt.text = Some("HEADER".to_string());
        th_txt.lines[0].end = 6;
        th_txt.font = Some(font.clone());
        nodes.push(th_txt);

        nodes.push(box_node(
            3,
            0,
            20.0,
            125.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_TBODY,
                ..NodeExt::default()
            }),
        ));
        for r in 0..5 {
            let mut tr = box_node(
                4 + r,
                3,
                20.0 + r as f32 * 25.0,
                25.0,
                Some(NodeExt {
                    table_role: TABLE_ROLE_TR,
                    ..NodeExt::default()
                }),
            );
            tr.division_disable = true;
            nodes.push(tr);
        }

        let mut snap = test_snapshot(nodes, 100.0);
        let (pages, total, _, _) = super::paginate(&mut snap).expect("paginate");
        assert_eq!(total, 2);
        // First continuation row (index 7 = row 3) must start at >= 120.0 (page 1 top 100 + thead 20).
        assert!(snap.nodes[7].y >= 119.5, "row y was {}", snap.nodes[7].y);
        // Both page 0 and page 1 content streams must render the header text ("HEADER" = 484541444552).
        assert!(pages[0].content.contains("<484541444552> Tj"));
        assert!(pages[1].content.contains("<484541444552> Tj"));
        // Original thead node y must remain restored at 0.0.
        assert!((snap.nodes[1].y - 0.0).abs() < 0.01);
    }

    #[test]
    fn named_page_switches_page_and_renders_margin_boxes() {
        use crate::snapshot::{MarginBoxSpec, NodeExt, PageRule};
        let b0 = box_node(
            0,
            -1,
            10.0,
            20.0,
            Some(NodeExt {
                page_name_idx: 0,
                ..NodeExt::default()
            }),
        );
        let b1 = box_node(
            1,
            -1,
            35.0,
            20.0,
            Some(NodeExt {
                page_name_idx: 1,
                ..NodeExt::default()
            }),
        );
        let mut t1 = text_node_lines(2, 1, 35.0, 16.0, 1, None);
        t1.text = Some("LAND".to_string());
        t1.lines[0].end = 4;
        t1.font = Some(crate::snapshot::Font {
            family: "Helvetica".to_string(),
            size_px: 12.0,
            weight: 400,
            italic: 0,
            color: [0.0, 0.0, 0.0, 1.0],
            line_height_px: 16.0,
            align: 0,
            letter_spacing_px: 0.0,
            word_spacing_px: 0.0,
            preserve_whitespace: false,
            decoration_line_mask: 0,
            decoration_thickness_px: 0.0,
        });
        let mut snap = test_snapshot(vec![b0, b1, t1], 100.0);
        snap.margin_top = 30.0;
        snap.margin_bottom = 30.0;
        snap.page_height_pt = 100.0 * PX_TO_PT + 60.0;
        snap.config.page_rules = vec![
            PageRule {
                selector_kind: 0,
                name: String::new(),
                size_pt: None,
                margin_pt: Some([30.0, 20.0, 30.0, 20.0]),
                margin_boxes: vec![MarginBoxSpec {
                    box_id: 2, // @top-center
                    content: "TOP".to_string(),
                    color: [0.0, 0.0, 0.0, 1.0],
                    bg: None,
                    family: "Helvetica".to_string(),
                    font_size_px: 10.0,
                    weight: 400,
                    italic: 0,
                    align: 1,
                    valign: 1,
                }],
            },
            PageRule {
                selector_kind: 4,
                name: "landscape".to_string(),
                // Shorter height than portrait page to verify slice_h_px does not drift
                size_pt: Some((841.89, 100.0)),
                margin_pt: Some([30.0, 20.0, 30.0, 20.0]),
                margin_boxes: Vec::new(),
            },
        ];
        let (pages, total, _, _) = super::paginate(&mut snap).expect("paginate");
        assert_eq!(total, 2);
        assert_eq!(pages[1].media_w, Some(841.89));
        assert_eq!(pages[1].media_h, Some(100.0));
        // "TOP" = 544F50 in hex
        assert!(pages[0].content.contains("<544F50> Tj"));
        // "LAND" = 4C414E44 in hex must render on the shorter landscape page 1
        assert!(pages[1].content.contains("<4C414E44> Tj"));
    }

    #[test]
    fn absolute_node_follows_containing_block_across_page_break() {
        use crate::snapshot::{NodeExt, BREAK_PAGE, POS_ABSOLUTE, POS_RELATIVE};
        // Containing block pushed to page 1 (y=100) by break-before: page.
        // Absolute child starts 15px below containing block -> must follow to y=115.
        let cb = box_node(
            0,
            -1,
            20.0,
            40.0,
            Some(NodeExt {
                break_before: BREAK_PAGE,
                position_kind: POS_RELATIVE,
                ..NodeExt::default()
            }),
        );
        let abs = box_node(
            1,
            0,
            35.0,
            10.0,
            Some(NodeExt {
                position_kind: POS_ABSOLUTE,
                containing_block: 0,
                ..NodeExt::default()
            }),
        );
        let mut snap = test_snapshot(vec![cb, abs], 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 2);
        assert!((snap.nodes[0].y - 100.0).abs() < 0.5);
        assert!((snap.nodes[1].y - 115.0).abs() < 0.5);
    }

    #[test]
    fn fixed_node_repeats_on_every_page_when_mode_is_repeat() {
        use crate::snapshot::{Font, NodeExt, BREAK_PAGE, FIXED_MODE_REPEAT, POS_FIXED};
        let font = Font {
            family: "Helvetica".to_string(),
            size_px: 12.0,
            weight: 400,
            italic: 0,
            color: [0.0, 0.0, 0.0, 1.0],
            line_height_px: 16.0,
            align: 0,
            letter_spacing_px: 0.0,
            word_spacing_px: 0.0,
            preserve_whitespace: false,
            decoration_line_mask: 0,
            decoration_thickness_px: 0.0,
        };
        let b0 = box_node(0, -1, 10.0, 20.0, None);
        let b1 = box_node(
            1,
            -1,
            35.0,
            20.0,
            Some(NodeExt {
                break_before: BREAK_PAGE,
                ..NodeExt::default()
            }),
        );
        let mut fixed_box = box_node(
            2,
            -1,
            5.0,
            16.0,
            Some(NodeExt {
                position_kind: POS_FIXED,
                ..NodeExt::default()
            }),
        );
        fixed_box.w = 100.0;
        let mut fixed_txt = text_node_lines(3, 2, 5.0, 16.0, 1, None);
        fixed_txt.text = Some("FIX".to_string());
        fixed_txt.lines[0].end = 3;
        fixed_txt.font = Some(font);
        let mut snap = test_snapshot(vec![b0, b1, fixed_box, fixed_txt], 100.0);
        snap.config.fixed_element_mode = FIXED_MODE_REPEAT;
        let (pages, total, _, _) = super::paginate(&mut snap).expect("paginate");
        assert_eq!(total, 2);
        // "FIX" = 464958
        assert!(pages[0].content.contains("<464958> Tj"));
        assert!(pages[1].content.contains("<464958> Tj"));
    }

    #[test]
    fn tagged_pdf_and_pdfa_2b_emit_struct_tree_xmp_and_output_intents() {
        use crate::snapshot::{Font, Metadata, NodeExt};
        let font = Font {
            family: "Helvetica".to_string(),
            size_px: 14.0,
            weight: 700,
            italic: 0,
            color: [0.0, 0.0, 0.0, 1.0],
            line_height_px: 18.0,
            align: 0,
            letter_spacing_px: 0.0,
            word_spacing_px: 0.0,
            preserve_whitespace: false,
            decoration_line_mask: 0,
            decoration_thickness_px: 0.0,
        };
        let h1 = box_node(
            0,
            -1,
            10.0,
            24.0,
            Some(NodeExt {
                struct_role: 5, // H1
                ..NodeExt::default()
            }),
        );
        let mut txt = text_node_lines(1, 0, 10.0, 18.0, 1, None);
        txt.text = Some("Hello".to_string());
        txt.lines[0].end = 5;
        txt.font = Some(font);

        let mut snap = test_snapshot(vec![h1, txt], 200.0);
        snap.config.tagged = true;
        snap.config.pdf_a = 1;
        snap.config.doc_lang = "en-US".to_string();
        snap.config.metadata = Some(Metadata {
            title: "Compliance Test".to_string(),
            author: "dompdf.js".to_string(),
            subject: String::new(),
            keywords: String::new(),
            creator: "dompdf.js".to_string(),
            producer: "dompdf.js".to_string(),
            creation_date: "D:20261208150000Z".to_string(),
            mod_date: "D:20261208150000Z".to_string(),
        });

        let (pages, total, fontctx, _) = super::paginate(&mut snap).expect("paginate");
        assert_eq!(total, 1);
        assert!(pages[0].content.contains("/H1 <</MCID 0>> BDC"));
        assert!(pages[0].content.contains("EMC"));

        let pdf_bytes = super::build_pdf(&snap, &pages, &fontctx, None);
        let pdf_str = String::from_utf8_lossy(&pdf_bytes);
        assert!(pdf_str.starts_with("%PDF-1.7\n"));
        assert!(pdf_str.contains("/MarkInfo << /Marked true >>"));
        assert!(pdf_str.contains("/StructTreeRoot "));
        assert!(pdf_str.contains("/ParentTree "));
        assert!(pdf_str.contains("/StructParents 0 /Tabs /S"));
        assert!(pdf_str.contains("/S /H1"));
        assert!(pdf_str.contains("/OutputIntents ["));
        assert!(pdf_str.contains("/S /GTS_PDFA1"));
        assert!(pdf_str.contains("<pdfaid:part>2</pdfaid:part>"));
        assert!(pdf_str.contains("<pdfaid:conformance>B</pdfaid:conformance>"));
        assert!(pdf_str.contains("/ID [<"));
    }

    #[test]
    fn forced_page_break_absorbs_upstream_shift_without_creating_blank_page() {
        use crate::snapshot::{
            NodeExt, BREAK_PAGE, TABLE_ROLE_TABLE, TABLE_ROLE_TBODY, TABLE_ROLE_THEAD,
            TABLE_ROLE_TR,
        };
        // Table spans page 0..1 with repeating thead (20px). Following section has
        // break-before: page and should stay at page 2 (y=200), NOT be pushed to page 3.
        let mut nodes = Vec::new();
        nodes.push(box_node(
            0,
            -1,
            0.0,
            140.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_TABLE,
                ..NodeExt::default()
            }),
        ));
        nodes.push(box_node(
            1,
            0,
            0.0,
            20.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_THEAD,
                ..NodeExt::default()
            }),
        ));
        nodes.push(box_node(
            2,
            0,
            20.0,
            120.0,
            Some(NodeExt {
                table_role: TABLE_ROLE_TBODY,
                ..NodeExt::default()
            }),
        ));
        for r in 0..4 {
            let mut tr = box_node(
                3 + r,
                2,
                20.0 + r as f32 * 30.0,
                30.0,
                Some(NodeExt {
                    table_role: TABLE_ROLE_TR,
                    ..NodeExt::default()
                }),
            );
            tr.division_disable = true;
            nodes.push(tr);
        }
        nodes.push(box_node(
            7,
            -1,
            150.0,
            30.0,
            Some(NodeExt {
                break_before: BREAK_PAGE,
                ..NodeExt::default()
            }),
        ));

        let mut snap = test_snapshot(nodes, 100.0);
        let total = super::assign_pages(&mut snap);
        assert_eq!(total, 3);
        assert!((snap.nodes[7].y - 200.0).abs() < 0.5, "section y was {}", snap.nodes[7].y);
    }
}
