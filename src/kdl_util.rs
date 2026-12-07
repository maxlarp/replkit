use kdl::KdlNode;

pub fn first_string_argument(node: &KdlNode) -> Option<&str> {
    node.entries()
        .iter()
        .find_map(|entry| entry.value().as_string())
}

pub fn string_field(node: &KdlNode, name: &str) -> Option<String> {
    if let Some(value) = node.get(name).and_then(|value| value.as_string()) {
        return Some(value.to_owned());
    }

    node.children()
        .and_then(|children| children.get(name))
        .and_then(first_string_argument)
        .map(str::to_owned)
}
