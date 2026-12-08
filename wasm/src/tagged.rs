//! Tagged PDF (PDF 1.7 / PDF/UA foundation) structure tree & Marked Content helpers.
//! Pure `std`, zero third-party dependencies.

use crate::pdf::PdfWriter;
use crate::snapshot::{Node, Snapshot};

/// Recorded Marked Content item on a single page.
#[derive(Clone, Debug)]
pub struct MarkedLeaf {
    pub mcid: u32,
    pub tag: &'static str,
    pub alt: String,
}

/// Map wire `struct_role` byte to standard PDF Structure Type name.
pub fn struct_role_name(role: u8) -> Option<&'static str> {
    match role {
        1 => Some("Document"),
        2 => Some("Div"),
        3 => Some("Sect"),
        4 => Some("Art"),
        5 => Some("H1"),
        6 => Some("H2"),
        7 => Some("H3"),
        8 => Some("H4"),
        9 => Some("H5"),
        10 => Some("H6"),
        11 => Some("P"),
        12 => Some("Span"),
        13 => Some("Table"),
        14 => Some("THead"),
        15 => Some("TBody"),
        16 => Some("TFoot"),
        17 => Some("TR"),
        18 => Some("TH"),
        19 => Some("TD"),
        20 => Some("Caption"),
        21 => Some("L"),
        22 => Some("LI"),
        23 => Some("Figure"),
        24 => Some("Link"),
        25 => Some("Artifact"),
        _ => None,
    }
}

/// Resolve the semantic PDF tag and optional alt text for a leaf node (text or image)
/// by inspecting the node itself and walking ancestors until a specific role is found.
pub fn resolve_leaf_tag(snap: &Snapshot, idx: usize) -> (&'static str, String) {
    let node: &Node = &snap.nodes[idx];
    if let Some(ext) = &node.ext {
        if let Some(name) = struct_role_name(ext.struct_role) {
            return (name, ext.alt_text.clone());
        }
        if !ext.alt_text.is_empty() && node.kind == 2 {
            return ("Figure", ext.alt_text.clone());
        }
    }
    if node.kind == 2 {
        return ("Figure", String::new());
    }
    // Walk up ancestors for text nodes to find H1..H6, P, TH, TD, LI, Caption, Link, etc.
    let mut cur = node.parent;
    let mut guard = 0;
    while cur >= 0 && (cur as usize) < snap.nodes.len() && guard < 32 {
        let anc = &snap.nodes[cur as usize];
        if let Some(ext) = &anc.ext {
            if let Some(name) = struct_role_name(ext.struct_role) {
                if name != "Div" && name != "Sect" && name != "Document" {
                    return (name, ext.alt_text.clone());
                }
            }
        }
        cur = anc.parent;
        guard += 1;
    }
    ("P", String::new())
}

/// Encode a UTF-8 string as UTF-16BE with BOM (`FEFF`) for PDF text strings (`/Alt`, `/Lang`, etc.).
pub fn encode_utf16be_bom(s: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + s.len() * 2);
    out.push(0xFE);
    out.push(0xFF);
    for u in s.encode_utf16() {
        out.push((u >> 8) as u8);
        out.push((u & 0xFF) as u8);
    }
    out
}

/// Emit `/StructTreeRoot`, `/Document` StructElem, leaf `/StructElem` objects, and `/ParentTree`.
/// Returns the indirect object ID of `/StructTreeRoot`.
pub fn emit_struct_tree(
    w: &mut PdfWriter,
    page_ids_first: u32,
    page_leaves: &[Vec<MarkedLeaf>],
) -> u32 {
    let struct_root_id = w.alloc(1);
    let doc_elem_id = w.alloc(1);
    let parent_tree_id = w.alloc(1);

    let total_leaves: u32 = page_leaves.iter().map(|v| v.len() as u32).sum();
    let leaf_ids_first = if total_leaves > 0 {
        w.alloc(total_leaves)
    } else {
        0
    };

    let mut next_leaf_id = leaf_ids_first;
    let mut doc_kids = Vec::with_capacity(total_leaves as usize);
    let mut parent_tree_nums = String::new();

    for (page_idx, leaves) in page_leaves.iter().enumerate() {
        let page_obj_id = page_ids_first + page_idx as u32;
        let mut page_refs = Vec::with_capacity(leaves.len());
        for leaf in leaves {
            let elem_id = next_leaf_id;
            next_leaf_id += 1;
            doc_kids.push(format!("{} 0 R", elem_id));
            page_refs.push(format!("{} 0 R", elem_id));

            let alt_entry = if !leaf.alt.is_empty() {
                let bytes = encode_utf16be_bom(&leaf.alt);
                format!(" /Alt {}", w.hex_string(elem_id, &bytes))
            } else {
                String::new()
            };
            let body = format!(
                "<< /Type /StructElem /S /{} /P {} 0 R /Pg {} 0 R /K {}{} >>",
                leaf.tag, doc_elem_id, page_obj_id, leaf.mcid, alt_entry
            );
            w.indirect(elem_id, &body);
        }
        parent_tree_nums.push_str(&format!("{} [{}] ", page_idx, page_refs.join(" ")));
    }

    let doc_body = format!(
        "<< /Type /StructElem /S /Document /P {} 0 R /K [{}] >>",
        struct_root_id,
        doc_kids.join(" ")
    );
    w.indirect(doc_elem_id, &doc_body);

    let parent_tree_body = format!("<< /Nums [{}] >>", parent_tree_nums.trim_end());
    w.indirect(parent_tree_id, &parent_tree_body);

    let root_body = format!(
        "<< /Type /StructTreeRoot /K [{} 0 R] /ParentTree {} 0 R /ParentTreeNextKey {} >>",
        doc_elem_id,
        parent_tree_id,
        page_leaves.len()
    );
    w.indirect(struct_root_id, &root_body);

    struct_root_id
}
