//! React component tree snapshot and formatter.

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct TreeNode {
    pub id: i64,
    #[serde(rename = "type")]
    pub node_type: i64,
    pub name: Option<String>,
    pub key: Option<String>,
    pub parent: i64,
}

const HEADER: &str = "# React component tree\n# Columns: depth id parent name [key=...]\n# Use `react inspect <id>` for props/hooks/state. IDs valid until next navigation.";

/// Formats the nodes as an indented tree, depth first from the roots (nodes
/// whose parent is 0).
///
/// The node list comes from the page, so it is not trusted to be a tree. The
/// walk keeps its own stack instead of recursing, and takes each parent's
/// child list out of the map when it is first used. Every node is in exactly
/// one child list, so it is queued and printed at most once. Duplicate ids,
/// cycles, and very deep chains therefore cannot exhaust the call stack,
/// repeat output, or grow the queue past the node count.
pub fn format_tree(nodes: &[TreeNode]) -> String {
    use std::collections::HashMap;
    let mut children: HashMap<i64, Vec<&TreeNode>> = HashMap::new();
    for n in nodes {
        children.entry(n.parent).or_default().push(n);
    }

    let mut lines: Vec<String> = vec![HEADER.to_string()];
    // Pending (node, depth), pushed in reverse so siblings pop in order.
    let mut pending: Vec<(&TreeNode, usize)> = children
        .remove(&0)
        .map(|roots| roots.into_iter().rev().map(|root| (root, 0)).collect())
        .unwrap_or_default();
    while let Some((node, depth)) = pending.pop() {
        lines.push(format_node(node, depth));
        if let Some(cs) = children.remove(&node.id) {
            pending.extend(cs.into_iter().rev().map(|child| (child, depth + 1)));
        }
    }
    lines.join("\n")
}

fn format_node(node: &TreeNode, depth: usize) -> String {
    let name = node
        .name
        .clone()
        .unwrap_or_else(|| type_name(node.node_type));
    let key = match &node.key {
        Some(k) => format!(" key={:?}", k),
        None => String::new(),
    };
    let parent = if node.parent == 0 {
        "-".to_string()
    } else {
        node.parent.to_string()
    };
    format!("{} {} {} {}{}", depth, node.id, parent, name, key)
}

fn type_name(t: i64) -> String {
    match t {
        11 => "Root".to_string(),
        12 => "Suspense".to_string(),
        13 => "SuspenseList".to_string(),
        _ => format!("({})", t),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: i64, parent: i64, name: &str) -> TreeNode {
        TreeNode {
            id,
            node_type: 5,
            name: Some(name.to_string()),
            key: None,
            parent,
        }
    }

    fn body(nodes: &[TreeNode]) -> Vec<String> {
        format_tree(nodes)
            .lines()
            .filter(|line| !line.starts_with('#'))
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn formats_depth_first_in_sibling_order() {
        let nodes = [
            node(1, 0, "App"),
            node(2, 1, "Header"),
            node(3, 2, "Logo"),
            node(4, 1, "Main"),
            node(5, 0, "Portal"),
        ];
        assert_eq!(
            body(&nodes),
            [
                "0 1 - App",
                "1 2 1 Header",
                "2 3 2 Logo",
                "1 4 1 Main",
                "0 5 - Portal",
            ]
        );
    }

    /// The page supplies the node list, so it can forge ids that make a node
    /// its own descendant. Each node is still printed once.
    #[test]
    fn cyclic_node_lists_terminate() {
        // Two nodes share id 1, so the second is a child of itself.
        let duplicate_id = [node(1, 0, "App"), node(1, 1, "Loop")];
        assert_eq!(body(&duplicate_id), ["0 1 - App", "1 1 1 Loop"]);

        // Id 0 is the root sentinel, so this node is its own parent.
        let self_parent = [node(0, 0, "Loop")];
        assert_eq!(body(&self_parent), ["0 0 - Loop"]);

        // A cycle that no root reaches is never walked.
        let unreachable = [node(1, 0, "App"), node(2, 3, "A"), node(3, 2, "B")];
        assert_eq!(body(&unreachable), ["0 1 - App"]);
    }

    /// Many nodes that share one id are all children of each other. Each is
    /// queued once, so the work stays linear in the node count.
    #[test]
    fn many_nodes_sharing_an_id_are_each_printed_once() {
        let count = 50_000;
        let mut nodes = vec![node(1, 0, "App")];
        nodes.extend((0..count).map(|_| node(1, 1, "Dup")));
        assert_eq!(body(&nodes).len(), count + 1);
    }

    #[test]
    fn deep_chains_do_not_recurse() {
        let depth = 200_000;
        let nodes: Vec<TreeNode> = (1..=depth).map(|id| node(id, id - 1, "N")).collect();
        let lines = body(&nodes);
        assert_eq!(lines.len(), depth as usize);
        assert_eq!(lines.last().unwrap(), "199999 200000 199999 N");
    }
}
