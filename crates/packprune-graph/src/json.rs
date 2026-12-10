//! What the graph's walk adds to the shared JSON tree (`packprune_pack::json`): JSON pointers and type names.

pub(crate) use packprune_pack::ids::{id_parts, type_name};
pub(crate) use packprune_pack::json::unescape_segment as unescape;
pub(crate) use packprune_pack::json::{Node, Seg};

/// `pointer` extended by one segment.
pub(crate) fn child(pointer: &str, seg: Seg<'_>) -> String {
    let mut out = String::with_capacity(pointer.len() + 8);
    out.push_str(pointer);
    out.push('/');
    match seg {
        Seg::Name(name) => packprune_pack::json::push_segment(&mut out, name),
        Seg::Index(index) => out.push_str(&index.to_string()),
    }
    out
}

/// The node's `type` string through [`type_name`], empty without one.
pub(crate) fn node_type(node: &Node) -> &str {
    node.string("type")
        .and_then(Node::as_str)
        .map_or("", type_name)
}
