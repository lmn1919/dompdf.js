//! PDF content stream drawing helpers (boxes, borders, shadows, text, images, watermarks, H/F).

use super::*;

pub(super) fn rect_pt(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32) -> (f32, f32, f32, f32) {
    let x0 = snap.margin_left + node.x * PX_TO_PT;
    let top_pt = page_h_pt - snap.margin_top - geo.header_h_pt
        - (node.y - page as f32 * content_h_px) * PX_TO_PT;
    let w = node.w * PX_TO_PT;
    let h = node.h * PX_TO_PT;
    let bottom = top_pt - h;
    (x0, bottom, w, h)
}

#[derive(Clone, Copy)]
pub(super) struct BoxFragment {
    x0: f32,
    bottom: f32,
    w: f32,
    h: f32,
    first: bool,
    last: bool,
}

pub(super) fn box_fragment_pt(
    snap: &Snapshot,
    geo: &Geo,
    node: &Node,
    page: u32,
    content_h_px: f32,
    page_h_pt: f32,
) -> Option<BoxFragment> {
    let band_top = page as f32 * content_h_px;
    let band_bottom = (page + 1) as f32 * content_h_px;
    let slice_override = super::SPAN_CELL_SLICE.with(|m| m.borrow().get(&node.id).copied());
    let (frag_top_px, frag_bottom_px, first, last) = if let Some((st, sb)) = slice_override {
        (st, sb, true, true)
    } else {
        let t = node.y.max(band_top);
        let b = (node.y + node.h).min(band_bottom);
        (t, b, t <= node.y + 1e-3, b >= node.y + node.h - 1e-3)
    };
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
        first,
        last,
    })
}

pub(super) fn fragment_radii_pt(node: &Node, w: f32, h: f32, first: bool, last: bool) -> Option<[f32; 4]> {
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

pub(super) fn collect_page_links(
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

pub(super) fn find_image<'a>(snap: &'a Snapshot, image_id: u32) -> Option<&'a Image> {
    snap.images.iter().find(|img| img.id == image_id)
}

pub(super) fn image_draw_rect_pt(node: &Node, img: &Image, box_x: f32, box_bottom: f32, box_w: f32, box_h: f32) -> (f32, f32, f32, f32) {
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

pub(super) fn image_needs_clip(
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

pub(super) fn draw_node(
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

pub(super) fn draw_box_bg(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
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

pub(super) fn draw_box_shadow(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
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

pub(super) fn draw_one_shadow(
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

pub(super) fn draw_box_border(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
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
                    out.push_str("[] 0 d\n0 J\n");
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
            out.push_str("[] 0 d\n0 J\n");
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

pub(super) fn draw_box(snap: &Snapshot, geo: &Geo, node: &Node, page: u32, content_h_px: f32, page_h_pt: f32, out: &mut String) {
    draw_box_shadow(snap, geo, node, page, content_h_px, page_h_pt, out);
    draw_box_bg(snap, geo, node, page, content_h_px, page_h_pt, out);
    draw_box_border(snap, geo, node, page, content_h_px, page_h_pt, out);
}

/// Resolve `${currentPage}` / `${totalPages}` placeholders.
pub(super) fn resolve_placeholders(content: &str, page: u32, total: u32) -> String {
    let cur = format!("{}", page + 1);
    let tot = format!("{}", total);
    content
        .replace("${currentPage}", &cur)
        .replace("${totalPages}", &tot)
        .replace("{{page}}", &cur)
        .replace("{{pages}}", &tot)
}

/// Whether text contains any char outside the WinAnsi range.
pub(super) fn has_non_latin(s: &str) -> bool {
    s.chars().any(|c| {
        let u = c as u32;
        u > 0xFF && !matches!(u, 0x20AC | 0x201A | 0x0192 | 0x201E | 0x2026 | 0x2020
            | 0x2021 | 0x02C6 | 0x2030 | 0x0160 | 0x2039 | 0x0152 | 0x017D
            | 0x2018 | 0x2019 | 0x201C | 0x201D | 0x2022 | 0x2013 | 0x2014
            | 0x02DC | 0x2122 | 0x0161 | 0x203A | 0x0153 | 0x017E | 0x0178)
    })
}

pub(super) fn is_monospace_family(family: &str) -> bool {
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

pub(super) fn latin_font_token(family: &str, weight: u16, italic: u8) -> &'static str {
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
pub(super) fn needs_faux_bold(requested_weight: u16, face_weight: u16) -> bool {
    requested_weight >= 700 && face_weight < 700
}

/// Stroke width for faux bold, in PDF user units (points). Mirrors Skia's
/// `fakeBoldStrokeWidth` heuristic used by Chrome/Edge: text_size / 24 at 9pt
/// and below, text_size / 32 at 36pt and above, interpolated in between.
pub(super) fn faux_bold_stroke_pt(fs_pt: f32) -> f32 {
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
pub(super) fn push_text_render_mode(out: &mut String, color: [f32; 4], fs_pt: f32, faux_bold: bool, hidden: bool) {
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

pub(super) fn select_cid_font<'a>(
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

pub(super) fn collect_used_cid_run(fontctx: &FontCtx, family: &str, weight: u16, italic: u8, text: &str) {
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

pub(super) fn auto_decoration_thickness_px(font_size_px: f32) -> f32 {
    (font_size_px / 16.0).max(1.0)
}

pub(super) fn draw_text_decoration_segment(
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

pub(super) fn draw_text_decorations(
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

pub(super) fn collect_used_cid_gids(snap: &Snapshot, fontctx: &FontCtx, total: u32) {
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

pub(super) fn draw_text_lines(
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

        let is_base14_courier = cid.is_none() && is_monospace_family(&font.family);
        // Base14 Courier has a slightly lower ascender than Helvetica/CJK (~0.80em).
        // Using 0.76 aligns its baseline with surrounding text and centers inline <code>.
        let ascent_ratio = if is_base14_courier { 0.76 } else { ASCENT };
        let baseline_px = line.draw_y + (line.h - font.size_px) / 2.0 + ascent_ratio * font.size_px;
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
            let base_text_w_px = if is_base14_courier {
                (bytes.len() as f32) * 0.6 * font.size_px + base_extra_px
            } else {
                (width_units as f32 / 1000.0) * font.size_px + base_extra_px
            };
            // When falling back from a web monospace font (e.g. JetBrains Mono / Consolas)
            // to Base14 Courier, gently distribute any width delta into Tc so inline <code>
            // pills stay horizontally balanced and don't collide with following text.
            let courier_fit_tc_px = if is_base14_courier
                && !allow_justify
                && bytes.len() >= 2
                && line.w > 1.0
                && (line.w - base_text_w_px).abs() > 0.5
            {
                let per_gap = (line.w - base_text_w_px) / (bytes.len() as f32 - 1.0);
                per_gap.clamp(-0.12 * font.size_px, 0.15 * font.size_px)
            } else {
                0.0
            };
            let justify_extra_px = if allow_justify && space_count > 0.0 {
                (line.w - base_text_w_px).max(0.0)
            } else {
                0.0
            };
            // See the CID branch above: line.x is already the browser-measured,
            // post-alignment position, so draw there directly instead of
            // re-deriving it from our own (possibly Helvetica-fallback) width.
            let x_pt = snap.margin_left + line.x * PX_TO_PT;
            let eff_letter_spacing_px = font.letter_spacing_px + courier_fit_tc_px;
            let tc = if eff_letter_spacing_px != 0.0 {
                eff_letter_spacing_px * PX_TO_PT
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

pub(super) fn hf_anchor_factors(position: u8) -> (f32, f32) {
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

pub(super) fn draw_hf_slot(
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
pub(super) fn draw_hf_region(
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

pub(super) fn resolve_page_watermark<'a>(snap: &'a Snapshot, page: u32) -> Option<&'a WatermarkSpec> {
    if !snap.per_page_watermark.is_empty() {
        let i = (page as usize).min(snap.per_page_watermark.len() - 1);
        snap.per_page_watermark[i].as_ref()
    } else {
        snap.config.static_watermark.as_ref()
    }
}

pub(super) fn draw_watermark(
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

pub(super) fn draw_header_footer(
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
