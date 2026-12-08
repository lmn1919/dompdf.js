//! Final PDF document assembler (XObjects, Fonts, AcroForm, Pages, StructTree, PDF/A, Catalog).

use super::*;

/// Build a ToUnicode CMap stream for a CID font, covering used gids.
pub(super) fn build_tounicode(cf: &crate::font::CidFont) -> Vec<u8> {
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
    } else if snap.config.object_streams && security.is_none() {
        w.header_version("1.5");
    } else {
        w.header();
    }
    if snap.config.object_streams && security.is_none() {
        w.enable_object_streams();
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

