//! The "what to move" tree: categories, groups and items. Ticking a category or group ticks everything under it,
//! and a parent shows partly ticked when only some of its children are.

use ferry_core::engine::effective_size;
use ferry_core::infrastructure::format;
use ferry_core::model::{Inventory, InventoryItem, MigrationCategory, Selection, item_modes};
use slint::{ModelRc, SharedString, VecModel};

use crate::TreeRow;

/// Category glyphs from the Windows icon font, as Ferry 1.0 shows them.
fn category_icon(category: MigrationCategory) -> &'static str {
    match category {
        MigrationCategory::WindowsSettings => "\u{E713}",
        MigrationCategory::Applications => "\u{E71D}",
        MigrationCategory::AppSettings => "\u{E90F}",
        MigrationCategory::BrowsersAndEmail => "\u{E774}",
        MigrationCategory::Files => "\u{E8B7}",
    }
}

struct Node {
    name: String,
    description: String,
    icon: &'static str,
    parent: Option<usize>,
    children: Vec<usize>,
    /// Index into the inventory's items, for item nodes.
    item: Option<usize>,
    /// None while only some children are ticked.
    checked: Option<bool>,
    expanded: bool,
    visible: bool,
    /// The item's modes (values) and the chosen one.
    modes: Vec<String>,
    mode: Option<usize>,
    /// The modes' display names, made once so unchanged rows compare equal.
    mode_names: ModelRc<SharedString>,
}

impl Node {
    fn header(name: String, description: String, icon: &'static str, parent: Option<usize>) -> Self {
        Node {
            name,
            description,
            icon,
            parent,
            children: Vec::new(),
            item: None,
            checked: Some(false),
            expanded: false,
            visible: true,
            modes: Vec::new(),
            mode: None,
            mode_names: ModelRc::default(),
        }
    }

    /// A group with no name (one group in a category) shows its items directly under the category.
    fn is_transparent(&self) -> bool {
        self.item.is_none() && self.parent.is_some() && self.name.is_empty()
    }
}

pub struct SelectionTree {
    /// nodes[0] is the root; categories are its children.
    nodes: Vec<Node>,
}

impl SelectionTree {
    pub fn new(inventory: &Inventory, initial: &Selection) -> Self {
        let mut tree = SelectionTree { nodes: vec![Node::header("All".into(), String::new(), "", None)] };
        let mut categories: Vec<MigrationCategory> = inventory.items.iter().map(|i| i.category).collect();
        categories.sort();
        categories.dedup();
        for category in categories {
            let category_node = tree.push(Node {
                expanded: category != MigrationCategory::AppSettings,
                ..Node::header(
                    category.display_name().into(),
                    category.description().into(),
                    category_icon(category),
                    Some(0),
                )
            });
            // Groups in the order they first appear, like LINQ's GroupBy.
            let mut groups: Vec<(&str, Vec<usize>)> = Vec::new();
            for (index, item) in inventory.items.iter().enumerate().filter(|(_, i)| i.category == category) {
                match groups.iter_mut().find(|(name, _)| *name == item.group) {
                    Some((_, items)) => items.push(index),
                    None => groups.push((&item.group, vec![index])),
                }
            }
            let single_unnamed = groups.len() == 1 && groups[0].0.is_empty();
            for (group, items) in groups {
                let group_node = tree.push(Node {
                    expanded: matches!(category, MigrationCategory::Files | MigrationCategory::WindowsSettings),
                    ..Node::header(group.into(), String::new(), "", Some(category_node))
                });
                for index in items {
                    tree.push(item_node(&inventory.items[index], index, group_node, initial));
                }
                tree.recalculate_up(group_node);
            }
            if single_unnamed {
                tree.nodes[category_node].expanded = true;
            }
        }
        tree
    }

    fn push(&mut self, node: Node) -> usize {
        let index = self.nodes.len();
        if let Some(parent) = node.parent {
            self.nodes[parent].children.push(index);
        }
        self.nodes.push(node);
        index
    }

    fn items(&self) -> impl Iterator<Item = &Node> {
        self.nodes.iter().filter(|n| n.item.is_some())
    }

    pub fn selected_count(&self) -> usize {
        self.items().filter(|n| n.checked == Some(true)).count()
    }

    pub fn to_selection(&self, inventory: &Inventory) -> Selection {
        let mut selection = Selection::default();
        for node in self.items().filter(|n| n.checked == Some(true)) {
            let id = &inventory.items[node.item.unwrap_or_default()].id;
            selection.item_ids.insert(id.clone());
            if let Some(mode) = node.mode.and_then(|m| node.modes.get(m)) {
                selection.modes.insert(id.clone(), mode.clone());
            }
        }
        selection
    }

    /// Ticks a node and everything under it, or unticks it if it was fully ticked.
    pub fn toggle(&mut self, node: usize) {
        let Some(target) = self.nodes.get(node) else { return };
        let value = target.checked != Some(true);
        let mut stack = vec![node];
        while let Some(n) = stack.pop() {
            self.nodes[n].checked = Some(value);
            stack.extend(self.nodes[n].children.iter().copied());
        }
        if let Some(parent) = self.nodes[node].parent {
            self.recalculate_up(parent);
        }
    }

    pub fn toggle_expanded(&mut self, node: usize) {
        if let Some(n) = self.nodes.get_mut(node) {
            n.expanded = !n.expanded;
        }
    }

    pub fn set_mode(&mut self, node: usize, mode: usize) {
        if let Some(n) = self.nodes.get_mut(node)
            && mode < n.modes.len()
        {
            n.mode = Some(mode);
        }
    }

    /// Ticks exactly the items `should_check` picks.
    pub fn apply(&mut self, inventory: &Inventory, should_check: impl Fn(&InventoryItem) -> bool) {
        for node in &mut self.nodes {
            if let Some(index) = node.item {
                node.checked = Some(should_check(&inventory.items[index]));
            }
        }
        self.recalculate_all(0);
    }

    /// Shows only items whose name or description contains `text`, expanding their parents to reveal them.
    pub fn apply_filter(&mut self, text: &str) {
        let needle = text.trim().to_lowercase();
        self.filter_node(0, &needle);
    }

    fn filter_node(&mut self, node: usize, needle: &str) -> bool {
        if self.nodes[node].item.is_some() {
            let n = &mut self.nodes[node];
            n.visible = needle.is_empty()
                || n.name.to_lowercase().contains(needle)
                || n.description.to_lowercase().contains(needle);
            return n.visible;
        }
        let mut any = false;
        for child in self.nodes[node].children.clone() {
            any |= self.filter_node(child, needle);
        }
        let n = &mut self.nodes[node];
        n.visible = any || needle.is_empty();
        if !needle.is_empty() && any {
            n.expanded = true;
        }
        n.visible
    }

    /// Re-derives a parent's state from its children, then its parent's.
    fn recalculate_up(&mut self, node: usize) {
        let mut current = Some(node);
        while let Some(n) = current {
            self.nodes[n].checked = self.derived_state(n);
            current = self.nodes[n].parent;
        }
    }

    fn recalculate_all(&mut self, node: usize) {
        for child in self.nodes[node].children.clone() {
            self.recalculate_all(child);
        }
        self.nodes[node].checked = self.derived_state(node);
    }

    fn derived_state(&self, node: usize) -> Option<bool> {
        let n = &self.nodes[node];
        if n.children.is_empty() {
            return n.checked;
        }
        let states = n.children.iter().map(|&c| self.nodes[c].checked);
        if states.clone().all(|s| s == Some(true)) {
            Some(true)
        } else if states.clone().all(|s| s == Some(false)) {
            Some(false)
        } else {
            None
        }
    }

    /// (selected size, size if everything were ticked) per node.
    fn sizes(&self, inventory: &Inventory) -> Vec<(i64, i64)> {
        let mut sizes = vec![(0, 0); self.nodes.len()];
        // Children always come after their parents, so walking backwards sees them first.
        for index in (0..self.nodes.len()).rev() {
            let node = &self.nodes[index];
            sizes[index] = match node.item {
                Some(item) => {
                    let total = item_size(&inventory.items[item], node);
                    (if node.checked == Some(true) { total } else { 0 }, total)
                }
                None => node.children.iter().fold((0, 0), |(s, t), &c| (s + sizes[c].0, t + sizes[c].1)),
            };
        }
        sizes
    }

    /// (ticked, total) items per node.
    fn counts(&self) -> Vec<(usize, usize)> {
        let mut counts = vec![(0, 0); self.nodes.len()];
        for index in (0..self.nodes.len()).rev() {
            let node = &self.nodes[index];
            counts[index] = match node.item {
                Some(_) => (usize::from(node.checked == Some(true)), 1),
                None => node.children.iter().fold((0, 0), |(s, t), &c| (s + counts[c].0, t + counts[c].1)),
            };
        }
        counts
    }

    /// The rows to show: visible nodes under expanded parents.
    pub fn rows(&self, inventory: &Inventory) -> Vec<TreeRow> {
        let sizes = self.sizes(inventory);
        let counts = self.counts();
        let mut rows = Vec::new();
        for &category in &self.nodes[0].children {
            self.add_rows(category, 0, inventory, &sizes, &counts, &mut rows);
        }
        rows
    }

    fn add_rows(
        &self,
        index: usize,
        depth: i32,
        inventory: &Inventory,
        sizes: &[(i64, i64)],
        counts: &[(usize, usize)],
        rows: &mut Vec<TreeRow>,
    ) {
        let node = &self.nodes[index];
        if !node.visible {
            return;
        }
        if node.is_transparent() {
            for &child in &node.children {
                self.add_rows(child, depth, inventory, sizes, counts, rows);
            }
            return;
        }
        let (size, total) = sizes[index];
        let size_text = if total > 0 {
            format::bytes(if size == total || node.checked == Some(false) { total } else { size })
        } else {
            String::new()
        };
        let row = match node.item {
            Some(item) => {
                let item = &inventory.items[item];
                TreeRow {
                    node: index as i32,
                    depth,
                    header: false,
                    name: node.name.as_str().into(),
                    description: node.description.as_str().into(),
                    warning: item.warnings.join(" ").into(),
                    check: check_state(node.checked),
                    size_text: size_text.into(),
                    modes: node.mode_names.clone(),
                    mode_index: node.mode.map_or(0, |m| m as i32),
                    mode_text: if node.modes.len() == 1 {
                        item_modes::display_name(&node.modes[0]).into()
                    } else {
                        SharedString::new()
                    },
                    ..TreeRow::default()
                }
            }
            None => {
                let (ticked, all) = counts[index];
                TreeRow {
                    node: index as i32,
                    depth,
                    header: true,
                    icon: node.icon.into(),
                    name: node.name.as_str().into(),
                    check: check_state(node.checked),
                    expandable: !node.children.is_empty(),
                    expanded: node.expanded,
                    count_text: if all == 0 { SharedString::new() } else { format!("{ticked} of {all}").into() },
                    size_text: size_text.into(),
                    ..TreeRow::default()
                }
            }
        };
        rows.push(row);
        if node.item.is_none() && node.expanded {
            for &child in &node.children {
                self.add_rows(child, depth + 1, inventory, sizes, counts, rows);
            }
        }
    }
}

fn item_node(item: &InventoryItem, index: usize, parent: usize, initial: &Selection) -> Node {
    let modes = item.available_modes.clone();
    let wanted = initial.modes.get(&item.id).or(item.default_mode.as_ref());
    let mode = wanted.and_then(|w| modes.iter().position(|m| m == w)).or(if modes.is_empty() { None } else { Some(0) });
    let names: Vec<SharedString> = modes.iter().map(|m| SharedString::from(item_modes::display_name(m))).collect();
    Node {
        item: Some(index),
        checked: Some(initial.contains(&item.id)),
        description: item.description.clone().unwrap_or_default(),
        modes,
        mode,
        mode_names: ModelRc::new(VecModel::from(names)),
        ..Node::header(item.name.clone(), String::new(), "", Some(parent))
    }
}

/// An item's size with the mode chosen in the tree (programs reinstalled with winget take no space).
fn item_size(item: &InventoryItem, node: &Node) -> i64 {
    let mut selection = Selection::default();
    if let Some(mode) = node.mode.and_then(|m| node.modes.get(m)) {
        selection.modes.insert(item.id.clone(), mode.clone());
    }
    effective_size(item, &selection)
}

fn check_state(checked: Option<bool>) -> i32 {
    match checked {
        Some(false) => 0,
        Some(true) => 1,
        None => 2,
    }
}

/// Selected item count and their size for the summary line under the tree.
pub fn summary(inventory: &Inventory, selection: &Selection) -> String {
    let size: i64 =
        inventory.items.iter().filter(|i| selection.contains(&i.id)).map(|i| effective_size(i, selection)).sum();
    format!("{} selected · {}", format::count(selection.item_ids.len() as i64, "item"), format::bytes(size))
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use super::*;

    /// Each item's id and whether it's ticked.
    fn ids_by_state(tree: &SelectionTree, inventory: &Inventory) -> HashMap<String, Option<bool>> {
        tree.items().map(|n| (inventory.items[n.item.unwrap()].id.clone(), n.checked)).collect()
    }

    fn item(id: &str, category: MigrationCategory, group: &str, size: i64, default: bool) -> InventoryItem {
        InventoryItem {
            id: id.into(),
            migrator_id: "test".into(),
            category,
            group: group.into(),
            name: id.into(),
            size_bytes: size,
            selected_by_default: default,
            ..InventoryItem::default()
        }
    }

    fn inventory() -> Inventory {
        Inventory {
            items: vec![
                item("docs", MigrationCategory::Files, "jane", 1000, true),
                item("pics", MigrationCategory::Files, "jane", 2000, true),
                item("music", MigrationCategory::Files, "bob", 4000, false),
                item("wifi", MigrationCategory::WindowsSettings, "", 0, true),
            ],
            ..Inventory::default()
        }
    }

    #[test]
    fn ticks_cascade_down_and_up() {
        let inventory = inventory();
        let mut tree = SelectionTree::new(&inventory, &Selection::defaults(&inventory));
        let rows = tree.rows(&inventory);
        // Settings sort before files; the unnamed settings group is not shown.
        let names: Vec<&str> = rows.iter().map(|r| r.name.as_str()).collect();
        assert_eq!(names[0], MigrationCategory::WindowsSettings.display_name());
        assert_eq!(names[1], "wifi");
        let files = rows.iter().find(|r| r.name == MigrationCategory::Files.display_name()).unwrap();
        assert_eq!(files.check, 2, "jane's items are ticked, bob's not");
        assert_eq!(files.count_text, "2 of 3");
        assert_eq!(files.size_text, format::bytes(3000));

        tree.toggle(files.node as usize);
        assert!(ids_by_state(&tree, &inventory).values().all(|s| *s == Some(true)));
        assert_eq!(tree.selected_count(), 4);

        let bob = tree.rows(&inventory).into_iter().find(|r| r.name == "bob").unwrap();
        tree.toggle(bob.node as usize);
        let files =
            tree.rows(&inventory).into_iter().find(|r| r.name == MigrationCategory::Files.display_name()).unwrap();
        assert_eq!(files.check, 2);
        let selection = tree.to_selection(&inventory);
        assert!(selection.contains("docs") && !selection.contains("music"));
    }

    #[test]
    fn presets_and_filter() {
        let inventory = inventory();
        let mut tree = SelectionTree::new(&inventory, &Selection::default());
        tree.apply(&inventory, |_| true);
        assert_eq!(tree.selected_count(), 4);
        tree.apply(&inventory, |i| i.selected_by_default);
        assert_eq!(tree.selected_count(), 3);

        tree.apply_filter("MUS");
        let rows = tree.rows(&inventory);
        assert!(rows.iter().any(|r| r.name == "music"));
        assert!(!rows.iter().any(|r| r.name == "docs" || r.name == "wifi"));
        tree.apply_filter("");
        assert!(tree.rows(&inventory).iter().any(|r| r.name == "docs"));
    }
}
