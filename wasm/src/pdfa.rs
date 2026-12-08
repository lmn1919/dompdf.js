//! PDF/A-2b (ISO 19005-2) compliance helpers: XMP metadata, minimal valid
//! sRGB v2.1 ICC profile, /OutputIntents, and deterministic trailer /ID.
//! Pure `std`, zero third-party dependencies.

use crate::pdf::PdfWriter;
use crate::snapshot::Snapshot;

fn xml_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convert PDF date string `D:YYYYMMDDHHmmSS[Z|+HH'mm']` to ISO-8601 for XMP.
fn pdf_date_to_iso8601(raw: &str) -> Option<String> {
    let s = raw.strip_prefix("D:").unwrap_or(raw);
    if s.len() < 8 {
        return None;
    }
    let b = s.as_bytes();
    if !b[0..8].iter().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let y = &s[0..4];
    let mo = &s[4..6];
    let d = &s[6..8];
    let (h, mi, sec) = if s.len() >= 14 && b[8..14].iter().all(|c| c.is_ascii_digit()) {
        (&s[8..10], &s[10..12], &s[12..14])
    } else {
        ("00", "00", "00")
    };
    Some(format!("{}-{}-{}T{}:{}:{}Z", y, mo, d, h, mi, sec))
}

/// Build an ISO 19005-2 compliant XMP metadata packet synchronized with `/Info`.
pub fn build_xmp_metadata(snap: &Snapshot) -> Vec<u8> {
    let meta = snap.config.metadata.as_ref();
    let title = meta.map(|m| m.title.as_str()).unwrap_or("");
    let author = meta.map(|m| m.author.as_str()).unwrap_or("");
    let subject = meta.map(|m| m.subject.as_str()).unwrap_or("");
    let keywords = meta.map(|m| m.keywords.as_str()).unwrap_or("");
    let creator = meta
        .map(|m| m.creator.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dompdf.js");
    let producer = meta
        .map(|m| m.producer.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("dompdf.js");
    let create_iso = meta
        .and_then(|m| pdf_date_to_iso8601(&m.creation_date))
        .unwrap_or_else(|| "2026-01-01T00:00:00Z".to_string());
    let mod_iso = meta
        .and_then(|m| pdf_date_to_iso8601(&m.mod_date))
        .unwrap_or_else(|| create_iso.clone());

    let mut xml = String::with_capacity(1536);
    xml.push_str("<?xpacket begin=\"\u{FEFF}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n");
    xml.push_str("<x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n");
    xml.push_str(" <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n");
    xml.push_str("  <rdf:Description rdf:about=\"\"\n");
    xml.push_str("    xmlns:pdfaid=\"http://www.aiim.org/pdfa/ns/id/\"\n");
    xml.push_str("    xmlns:dc=\"http://purl.org/dc/elements/1.1/\"\n");
    xml.push_str("    xmlns:xmp=\"http://ns.adobe.com/xap/1.0/\"\n");
    xml.push_str("    xmlns:pdf=\"http://ns.adobe.com/pdf/1.3/\">\n");
    xml.push_str("   <pdfaid:part>2</pdfaid:part>\n");
    xml.push_str("   <pdfaid:conformance>B</pdfaid:conformance>\n");
    xml.push_str(&format!("   <pdf:Producer>{}</pdf:Producer>\n", xml_escape(producer)));
    if !keywords.is_empty() {
        xml.push_str(&format!("   <pdf:Keywords>{}</pdf:Keywords>\n", xml_escape(keywords)));
    }
    xml.push_str(&format!("   <xmp:CreatorTool>{}</xmp:CreatorTool>\n", xml_escape(creator)));
    xml.push_str(&format!("   <xmp:CreateDate>{}</xmp:CreateDate>\n", create_iso));
    xml.push_str(&format!("   <xmp:ModifyDate>{}</xmp:ModifyDate>\n", mod_iso));
    if !title.is_empty() {
        xml.push_str("   <dc:title><rdf:Alt><rdf:li xml:lang=\"x-default\">");
        xml.push_str(&xml_escape(title));
        xml.push_str("</rdf:li></rdf:Alt></dc:title>\n");
    }
    if !author.is_empty() {
        xml.push_str("   <dc:creator><rdf:Seq><rdf:li>");
        xml.push_str(&xml_escape(author));
        xml.push_str("</rdf:li></rdf:Seq></dc:creator>\n");
    }
    if !subject.is_empty() {
        xml.push_str("   <dc:description><rdf:Alt><rdf:li xml:lang=\"x-default\">");
        xml.push_str(&xml_escape(subject));
        xml.push_str("</rdf:li></rdf:Alt></dc:description>\n");
    }
    xml.push_str("  </rdf:Description>\n");
    xml.push_str(" </rdf:RDF>\n");
    xml.push_str("</x:xmpmeta>\n");
    xml.push_str("<?xpacket end=\"w\"?>\n");
    xml.into_bytes()
}

/// Build a minimal, spec-compliant ICC v2.1 sRGB (IEC 61966-2.1) RGB Matrix/TRC profile.
pub fn build_minimal_srgb_icc() -> Vec<u8> {
    fn put_u32(v: &mut Vec<u8>, x: u32) {
        v.extend_from_slice(&x.to_be_bytes());
    }
    fn put_s15f16(v: &mut Vec<u8>, x: f64) {
        let fixed = (x * 65536.0).round() as i32;
        v.extend_from_slice(&fixed.to_be_bytes());
    }
    fn xyz_tag(x: f64, y: f64, z: f64) -> Vec<u8> {
        let mut b = Vec::with_capacity(20);
        b.extend_from_slice(b"XYZ ");
        put_u32(&mut b, 0);
        put_s15f16(&mut b, x);
        put_s15f16(&mut b, y);
        put_s15f16(&mut b, z);
        b
    }
    fn text_tag(s: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"text");
        put_u32(&mut b, 0);
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        b
    }
    fn desc_tag(s: &str) -> Vec<u8> {
        let mut b = Vec::new();
        b.extend_from_slice(b"desc");
        put_u32(&mut b, 0);
        put_u32(&mut b, (s.len() + 1) as u32);
        b.extend_from_slice(s.as_bytes());
        b.push(0);
        // Unicode language code + count (0) + ScriptCode (0 + 1 + 67 zero bytes)
        put_u32(&mut b, 0);
        put_u32(&mut b, 0);
        b.extend_from_slice(&[0u8; 70]);
        b
    }
    fn gamma_curv_tag(gamma_u8f8: u16) -> Vec<u8> {
        let mut b = Vec::with_capacity(16);
        b.extend_from_slice(b"curv");
        put_u32(&mut b, 0);
        put_u32(&mut b, 1);
        b.extend_from_slice(&gamma_u8f8.to_be_bytes());
        b.extend_from_slice(&[0u8; 2]); // 4-byte align
        b
    }

    // Standard sRGB D50-adapted primaries + gamma 2.2 (0x0233 = 2.1992)
    let desc = desc_tag("sRGB IEC61966-2.1");
    let cprt = text_tag("Public Domain");
    let wtpt = xyz_tag(0.95045, 1.00000, 1.08905);
    let rxyz = xyz_tag(0.43607, 0.22249, 0.01392);
    let gxyz = xyz_tag(0.38515, 0.71687, 0.09708);
    let bxyz = xyz_tag(0.14307, 0.06061, 0.71410);
    let trc = gamma_curv_tag(0x0233);

    // 9 required tags for RGB display profile (rTRC/gTRC/bTRC share the same data block).
    let unique_blocks: [(&[u8; 4], &[u8]); 7] = [
        (b"desc", &desc),
        (b"cprt", &cprt),
        (b"wtpt", &wtpt),
        (b"rXYZ", &rxyz),
        (b"gXYZ", &gxyz),
        (b"bXYZ", &bxyz),
        (b"rTRC", &trc),
    ];

    let header_len = 128usize;
    let tag_count = 9usize;
    let table_len = 4 + tag_count * 12;
    let mut offset = header_len + table_len;
    let mut offsets: Vec<(usize, usize)> = Vec::new();
    let mut data_buf = Vec::new();
    for &(_, block) in &unique_blocks {
        offsets.push((offset, block.len()));
        data_buf.extend_from_slice(block);
        let pad = (4 - (block.len() % 4)) % 4;
        data_buf.extend(std::iter::repeat(0u8).take(pad));
        offset += block.len() + pad;
    }
    let total_size = offset as u32;

    let mut out = Vec::with_capacity(total_size as usize);
    // 128-byte ICC v2.1 header
    put_u32(&mut out, total_size);
    out.extend_from_slice(b"ADBE"); // Preferred CMM
    out.extend_from_slice(&[0x02, 0x10, 0x00, 0x00]); // Version 2.1.0.0
    out.extend_from_slice(b"mntr"); // Display device
    out.extend_from_slice(b"RGB "); // Data color space
    out.extend_from_slice(b"XYZ "); // PCS
    out.extend_from_slice(&[0u8; 12]); // Date/time
    out.extend_from_slice(b"acsp"); // Profile file signature
    out.extend_from_slice(b"APPL"); // Primary platform
    out.extend_from_slice(&[0u8; 24]); // Flags, manufacturer, model, attributes, intent
    // PCS illuminant D50
    put_s15f16(&mut out, 0.9642);
    put_s15f16(&mut out, 1.0000);
    put_s15f16(&mut out, 0.8249);
    out.extend_from_slice(b"ADBE"); // Creator
    out.extend_from_slice(&[0u8; 44]); // Profile ID + reserved -> reaches 128 bytes
    debug_assert_eq!(out.len(), 128);

    // Tag table
    put_u32(&mut out, tag_count as u32);
    for (i, &(sig, _)) in unique_blocks.iter().enumerate() {
        out.extend_from_slice(sig);
        put_u32(&mut out, offsets[i].0 as u32);
        put_u32(&mut out, offsets[i].1 as u32);
    }
    // gTRC and bTRC alias rTRC
    let trc_entry = offsets[6];
    for sig in [b"gTRC", b"bTRC"] {
        out.extend_from_slice(sig);
        put_u32(&mut out, trc_entry.0 as u32);
        put_u32(&mut out, trc_entry.1 as u32);
    }
    out.extend_from_slice(&data_buf);
    out
}

/// Compute a deterministic 16-byte PDF trailer `/ID` (required by PDF/A).
pub fn deterministic_file_id(snap: &Snapshot, page_count: u32) -> [u8; 16] {
    let mut h1: u64 = 0xcbf29ce484222325;
    let mut h2: u64 = 0x84222325cbf29ce4;
    let mut mix = |bytes: &[u8]| {
        for &b in bytes {
            h1 ^= b as u64;
            h1 = h1.wrapping_mul(0x100000001b3);
            h2 = h2.wrapping_add(b as u64).wrapping_mul(0x9e3779b97f4a7c15);
        }
    };
    mix(&page_count.to_le_bytes());
    mix(&snap.page_width_pt.to_le_bytes());
    mix(&snap.page_height_pt.to_le_bytes());
    mix(&(snap.nodes.len() as u32).to_le_bytes());
    if let Some(m) = &snap.config.metadata {
        mix(m.title.as_bytes());
        mix(m.creation_date.as_bytes());
    }
    let mut id = [0u8; 16];
    id[0..8].copy_from_slice(&h1.to_be_bytes());
    id[8..16].copy_from_slice(&h2.to_be_bytes());
    id
}

/// Emit XMP Metadata stream, sRGB ICC Profile stream, and OutputIntent dict.
/// Returns `(metadata_obj_id, output_intent_obj_id)`.
pub fn emit_pdfa_objects(w: &mut PdfWriter, snap: &Snapshot, compress: bool) -> (u32, u32) {
    let metadata_id = w.alloc(1);
    let icc_id = w.alloc(1);
    let output_intent_id = w.alloc(1);

    // XMP metadata must remain uncompressed in PDF/A for external tool inspection.
    let xmp = build_xmp_metadata(snap);
    w.stream(metadata_id, " /Type /Metadata /Subtype /XML", &xmp);

    // Embedded sRGB ICC profile
    let icc = build_minimal_srgb_icc();
    if compress {
        let deflated = crate::deflate::zlib_deflate(&icc);
        w.stream_compressed(icc_id, " /N 3", &deflated);
    } else {
        let stored = crate::pdf::zlib_store(&icc);
        w.stream(icc_id, " /N 3 /Filter /FlateDecode", &stored);
    }

    let oi_body = format!(
        "<< /Type /OutputIntent /S /GTS_PDFA1 /OutputConditionIdentifier (sRGB IEC61966-2.1) /RegistryName (http://www.color.org) /Info (sRGB IEC61966-2.1) /DestOutputProfile {} 0 R >>",
        icc_id
    );
    w.indirect(output_intent_id, &oi_body);

    (metadata_id, output_intent_id)
}
