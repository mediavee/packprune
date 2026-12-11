use packprune_pack::ids::type_name;
use packprune_pack::json::Node;
use packprune_pack::{Interner, ResourceId};

pub(crate) const DEFAULT_NAMESPACE: &str = "minecraft";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct Id<'i> {
    pub(crate) id: ResourceId,
    pub(crate) ns: &'i str,
    pub(crate) path: &'i str,
}

impl<'i> Id<'i> {
    pub(crate) fn parse(interner: &'i Interner, value: &str) -> Option<Self> {
        let id = ResourceId::parse(interner, value)?;
        Some(Self {
            id,
            ns: interner.resolve(id.ns),
            path: interner.resolve(id.path),
        })
    }

    pub(crate) fn file(&self, dir: &str, suffix: &str) -> String {
        let dir = if dir.is_empty() {
            String::new()
        } else {
            format!("{dir}/")
        };
        format!("assets/{}/{dir}{}{suffix}", self.ns, self.path)
    }

    pub(crate) fn text(&self) -> String {
        format!("{}:{}", self.ns, self.path)
    }
}

pub(crate) fn source_type(node: &Node) -> String {
    node.get("type")
        .and_then(Node::as_str)
        .map_or_else(String::new, |value| type_name(value).to_owned())
}
