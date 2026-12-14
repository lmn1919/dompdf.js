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
            object_streams: false,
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
fn object_streams_compress_indirect_objects_and_shrink_pdf() {
    use crate::snapshot::{Font, NodeExt};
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
    let mut nodes = Vec::new();
    for i in 0..40u32 {
        let mut t = text_node_lines(
            i,
            -1,
            i as f32 * 20.0,
            16.0,
            1,
            Some(NodeExt {
                struct_role: 11, // P
                ..NodeExt::default()
            }),
        );
        t.text = Some(format!("Paragraph {}", i));
        t.lines[0].end = t.text.as_ref().unwrap().len() as u32;
        t.font = Some(font.clone());
        nodes.push(t);
    }

    let mut snap_plain = test_snapshot(nodes, 200.0);
    snap_plain.config.tagged = true;
    snap_plain.config.compress = true;
    let (pages, _, fontctx, _) = super::paginate(&mut snap_plain).expect("paginate");
    let plain_bytes = super::build_pdf(&snap_plain, &pages, &fontctx, None);

    snap_plain.config.object_streams = true;
    let objstm_bytes = super::build_pdf(&snap_plain, &pages, &fontctx, None);
    let objstm_str = String::from_utf8_lossy(&objstm_bytes);

    assert!(objstm_str.starts_with("%PDF-1.5\n"));
    assert!(objstm_str.contains("/Type /ObjStm"));
    assert!(objstm_str.contains("/Type /XRef"));
    assert!(
        objstm_bytes.len() < plain_bytes.len(),
        "expected object_streams ({}) < plain ({})",
        objstm_bytes.len(),
        plain_bytes.len()
    );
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

#[test]
fn rowspan_cell_stretches_instead_of_moving_when_rows_cross_page() {
    use crate::snapshot::{
        NodeExt, TABLE_ROLE_SPAN_CELL, TABLE_ROLE_TABLE, TABLE_ROLE_TBODY, TABLE_ROLE_THEAD,
        TABLE_ROLE_TR,
    };
    // Table with repeating thead (20px) and 4 body rows (30px each) on 100px
    // pages. A rowspan=4 cell (deferred after all rows, as snapshot.ts emits it)
    // covers every body row. When later rows are pushed to page 2 the merged
    // cell must keep its top on page 1 and grow down to the last row.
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
        2,
        20.0,
        120.0,
        Some(NodeExt {
            table_role: TABLE_ROLE_SPAN_CELL,
            ..NodeExt::default()
        }),
    ));

    let mut snap = test_snapshot(nodes, 100.0);
    super::assign_pages(&mut snap);
    let span = &snap.nodes[7];
    let last_row = &snap.nodes[6];
    assert!(last_row.y > 100.0, "last row should move to page 2, y={}", last_row.y);
    assert!((span.y - 20.0).abs() < 0.5, "span cell top moved to {}", span.y);
    assert!(
        (span.y + span.h - (last_row.y + last_row.h)).abs() < 0.5,
        "span bottom {} != last row bottom {}",
        span.y + span.h,
        last_row.y + last_row.h
    );
}

#[test]
fn rowspan_cell_internal_flow_clears_repeated_thead_without_spurious_gap() {
    use crate::snapshot::{
        NodeExt, TABLE_ROLE_SPAN_CELL, TABLE_ROLE_TABLE, TABLE_ROLE_TBODY, TABLE_ROLE_THEAD,
        TABLE_ROLE_TR,
    };
    // 100px pages, 20px repeating thead, 4 rows (30px each) starting at y=20.
    // A rowspan=4 cell contains two paragraphs: p1 at y=85..97 (page 0) and
    // p2 at y=103..115 (page 1, inside the repeated thead band 100..120).
    // Row 3 (y=80..110) is pushed to page 1 (y=120), which must NOT inject a
    // spurious gap into p2 beyond clearing the repeated thead + top padding.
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
    // Deferred rowspan cell (index 7) with 6px top padding and 2 text nodes.
    nodes.push(box_node(
        7,
        2,
        20.0,
        120.0,
        Some(NodeExt {
            table_role: TABLE_ROLE_SPAN_CELL,
            ..NodeExt::default()
        }),
    ));
    let mut t1 = box_node(8, 7, 26.0, 12.0, None);
    t1.kind = 1;
    t1.text = Some("first".into());
    t1.lines.push(crate::snapshot::Line {
        x: 10.0,
        y: 26.0,
        w: 40.0,
        h: 12.0,
        start: 0,
        end: 5,
        page: 0,
        draw_y: 26.0,
    });
    nodes.push(t1);

    let mut t2 = box_node(9, 7, 103.0, 12.0, None);
    t2.kind = 1;
    t2.text = Some("page2-a".into());
    t2.lines.push(crate::snapshot::Line {
        x: 10.0,
        y: 103.0,
        w: 40.0,
        h: 12.0,
        start: 0,
        end: 7,
        page: 1,
        draw_y: 103.0,
    });
    nodes.push(t2);

    let mut t3 = box_node(10, 7, 121.0, 12.0, None);
    t3.kind = 1;
    t3.text = Some("page2-b".into());
    t3.lines.push(crate::snapshot::Line {
        x: 10.0,
        y: 121.0,
        w: 40.0,
        h: 12.0,
        start: 0,
        end: 7,
        page: 1,
        draw_y: 121.0,
    });
    nodes.push(t3);

    let mut snap = test_snapshot(nodes, 100.0);
    super::assign_pages(&mut snap);
    // t1 stays anchored at y=26 on page 0.
    assert!((snap.nodes[8].lines[0].y - 26.0).abs() < 0.5);
    // t2 clears repeated thead (100 + 20) + 6px top padding = 126.
    assert!(
        (snap.nodes[9].lines[0].y - 126.0).abs() < 0.5,
        "t2.y was {}",
        snap.nodes[9].lines[0].y
    );
    // t3 preserves its exact 18px delta from t2 (121 - 103 = 18).
    let delta = snap.nodes[10].lines[0].y - snap.nodes[9].lines[0].y;
    assert!((delta - 18.0).abs() < 0.5, "t3 - t2 delta was {}", delta);
}

#[test]
fn measured_text_preserves_inline_whitespace() {
    assert_eq!(
        super::prepare_text_for_pdf(" World", true),
        " World"
    );

    assert_eq!(
        super::prepare_text_for_pdf("Hello ", true),
        "Hello "
    );

    assert_eq!(
        super::prepare_text_for_pdf(" ", true),
        " "
    );

    assert_eq!(
        super::prepare_text_for_pdf("A  B", true),
        "A  B"
    );
}

#[test]
fn unmeasured_text_retains_html_whitespace_collapsing() {
    assert_eq!(
        super::prepare_text_for_pdf("  Hello   World  ", false),
        "Hello World"
    );

    assert_eq!(
        super::prepare_text_for_pdf(" \t\n ", false),
        ""
    );
}

#[test]
fn dotted_border_uses_zero_length_dashes() {
    assert_eq!(
        super::dash_pattern_pt(super::BORDER_DOTTED, 2.0),
        Some((0.0, 4.0))
    );
}

#[test]
fn dashed_border_retains_existing_pattern() {
    assert_eq!(
        super::dash_pattern_pt(super::BORDER_DASHED, 2.0),
        Some((6.0, 4.0))
    );
}

#[test]
fn solid_border_has_no_dash_pattern() {
    assert_eq!(
        super::dash_pattern_pt(super::BORDER_SOLID, 2.0),
        None
    );
}