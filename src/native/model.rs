use std::borrow::Cow;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use crate::clean_run::ltr;
use crate::engine::data::format_size;
use crate::engine::diskmap::{AnalysisResult, Kind, NONE, Snapshot, Tree, dups, owners};
use crate::i18n;

pub const ROW_LIMIT: usize = 250;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Folder,
    Largest,
    Duplicates,
    Programs,
}

impl View {
    pub const ALL: [Self; 4] = [Self::Folder, Self::Largest, Self::Duplicates, Self::Programs];

    pub fn label(self) -> &'static str {
        ["disk.tab.items", "disk.tab.largest", "disk.tab.copies", "disk.tab.apps"][self as usize]
    }
}

#[derive(Clone, Copy)]
pub enum Entry {
    Node(u32),
    Group(usize),
    Program(usize),
    ResultsPage(usize),
}

pub struct Row {
    pub entry: Entry,
    pub title: String,
    pub sub: String,
    pub size: String,
    pub fraction: f32,
    pub tint: usize,
}

impl Row {
    fn new(entry: Entry, title: &str, sub: &str, bytes: u64, total: u64, tint: usize) -> Self {
        let fraction = if total == 0 { 0.0 } else { (bytes.min(total) as f64 / total as f64) as f32 };
        Self { entry, title: ltr(title), sub: ltr(sub), size: format_size(bytes), fraction, tint }
    }

    fn page(start: usize, key: &'static str) -> Self {
        Self { entry: Entry::ResultsPage(start), title: i18n::get(key), sub: String::new(), size: String::new(), fraction: 0.0, tint: 7 }
    }

    pub fn caption(&self) -> String {
        match (self.size.is_empty(), self.sub.is_empty()) {
            (true, _) => self.title.clone(),
            (false, true) => format!("{}\t{}", self.size, self.title),
            (false, false) => format!("{}\t{}  ·  {}", self.size, self.title, self.sub),
        }
    }
}

#[derive(Default)]
pub struct Selection {
    pub title: String,
    pub path: String,
    pub meta: String,
    pub kind: String,
    pub tint: usize,
    pub directory: bool,
    pub owner: String,
    pub copies: String,
}

pub struct Model {
    snapshot: Option<Snapshot>,
    duplicates: Option<dups::Report>,
    duplicate_group: HashMap<u32, usize>,
    owners: Option<owners::Owners>,
    current: u32,
    folder_children: Vec<u32>,
    pub selected: Option<u32>,
    pub view: View,
    expanded: Option<Entry>,
    results_start: usize,
    pub rows: Vec<Row>,
    pub legend: Vec<(usize, String)>,
    pub location: String,
    pub current_name: String,
    pub selection: String,
    pub selection_info: Option<Selection>,
    pub status: String,
    hover: Option<(u32, String)>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            snapshot: None, duplicates: None, duplicate_group: HashMap::new(), owners: None, current: 0, folder_children: Vec::new(), selected: None,
            view: View::Folder, expanded: None, results_start: 0, rows: Vec::new(), legend: Vec::new(),
            location: String::new(), current_name: String::new(), selection: String::new(), selection_info: None,
            status: i18n::get("native.disk.scan.first"),
            hover: None,
        }
    }
}

impl Model {
    pub fn tree(&self) -> Option<&Arc<Tree>> {
        self.snapshot.as_ref().map(|snapshot| &snapshot.tree)
    }

    pub fn current(&self) -> u32 { self.current }

    pub fn breadcrumbs(&self) -> Vec<(u32, String)> {
        let Some(tree) = self.tree() else { return Vec::new() };
        let mut chain = tree.ancestors(self.current);
        chain.pop();
        chain.into_iter().map(|node| (node, ltr(tree.name_of(node)))).collect()
    }

    pub fn subfolders(&self, limit: usize) -> Vec<(u32, String)> {
        let Some(tree) = self.tree() else { return Vec::new() };
        self.folder_children.iter().copied()
            .filter(|&node| tree.nodes.get(node as usize).is_some_and(|item| item.kind == Kind::Dir))
            .take(limit)
            .map(|node| (node, format!("{}  ·  {}", ltr(tree.name_of(node)), format_size(tree.nodes[node as usize].size))))
            .collect()
    }

    pub fn has_folders_menu(&self) -> bool {
        let Some(tree) = self.tree() else { return false };
        self.current != 0 || self.folder_children.iter().any(|&node| {
            tree.nodes.get(node as usize).is_some_and(|item| item.kind == Kind::Dir)
        })
    }

    pub fn hover(&mut self, node: Option<u32>) -> bool {
        if self.hover.as_ref().map(|(node, _)| *node) == node { return false; }
        self.hover = node.and_then(|node| {
            let tree = self.tree()?;
            let item = tree.nodes.get(node as usize)?;
            let fraction = percent(item.size, tree.nodes[self.current as usize].size);
            Some((node, format!("{}  ·  {}  ·  {fraction}", display_name(tree, node), format_size(item.size))))
        });
        true
    }

    pub fn can_go_up(&self) -> bool {
        self.current != 0 || self.expanded.is_some()
    }

    pub fn needs_analysis(&self, view: View) -> bool {
        match view {
            View::Duplicates => self.duplicates.is_none(),
            View::Programs => self.owners.is_none(),
            _ => false,
        }
    }

    pub fn selected_kind(&self) -> Option<Kind> {
        let node = self.selected?;
        self.tree()?.nodes.get(node as usize).map(|item| item.kind)
    }

    pub fn reveal_target(&self) -> Option<(PathBuf, bool)> {
        let tree = self.tree()?;
        let node = self.selected.unwrap_or(self.current);
        let item = tree.nodes.get(node as usize)?;
        Some(if item.kind == Kind::Small {
            (tree.path_of(if item.parent == NONE { 0 } else { item.parent }), true)
        } else {
            (tree.path_of(node), item.kind == Kind::Dir)
        })
    }

    pub fn related(&self, view: View, node: u32) -> Option<Entry> {
        match view {
            View::Duplicates => self.duplicate_group.get(&node).copied().map(Entry::Group),
            View::Programs => self.owners.as_ref()?.of(self.tree()?, node).map(Entry::Program),
            _ => None,
        }
    }

    fn reset_selection(&mut self) {
        self.selected = None;
        self.selection.clear();
        self.selection_info = None;
        self.hover = None;
    }

    fn enter_folder(&mut self, node: u32, folder_view: bool) {
        self.current = node;
        if folder_view { self.view = View::Folder; }
        self.expanded = None;
        self.results_start = 0;
        self.refresh_folder();
    }

    pub fn load(&mut self, snapshot: Snapshot) {
        *self = Self { snapshot: Some(snapshot), ..Self::default() };
        self.refresh_folder();
    }

    pub fn finish_analysis(&mut self, analysis: AnalysisResult) {
        match analysis {
            AnalysisResult::Duplicates(report) => {
                self.duplicate_group = report.groups.iter().enumerate()
                    .flat_map(|(index, group)| group.members.iter().map(move |&node| (node, index))).collect();
                self.duplicates = Some(report);
            }
            AnalysisResult::Owners(owners) => self.owners = Some(owners),
        }
        if let Some(tree) = self.tree() { self.status = folder_status(tree, self.current); }
        self.refresh_rows();
        if let Some(node) = self.selected.take() { self.select(node); }
    }

    pub fn show(&mut self, view: View) {
        self.view = view;
        self.expanded = None;
        self.results_start = 0;
        self.refresh_rows();
    }

    pub fn select(&mut self, node: u32) -> bool {
        if self.selected == Some(node) { return false; }
        let (Some(tree), Some(item)) = (self.tree(), self.tree().and_then(|t| t.nodes.get(node as usize))) else { return false };
        let parent_bytes = if item.parent != NONE { tree.nodes[item.parent as usize].size } else { item.size };
        let (fraction, amount) = (percent(item.size, parent_bytes), format_size(item.size));
        let directory = item.kind == Kind::Dir;
        let metadata = if directory { i18n::fmt("disk.meta.dir", &[&amount, &item.files.to_string(), &fraction]) }
            else { i18n::fmt("disk.meta.file", &[&amount, &fraction]) };
        let detail = if item.kind == Kind::Small { display_name(tree, node).into_owned() } else { tree.path_of(node).display().to_string() };
        let tint = tree.dominant(node);
        let kind = if directory { i18n::get("disk.type.folder") } else { i18n::get(&format!("cat.{tint}")) };
        let owner = self.owners.as_ref().and_then(|o| o.of(tree, node).and_then(|i| o.list.get(i))).map_or_else(String::new, |o| ltr(&o.name));
        let copies = self.duplicate_group.get(&node).and_then(|&i| self.duplicates.as_ref()?.groups.get(i))
            .map_or_else(String::new, |g| i18n::fmt("disk.copies", &[&g.members.len().to_string()]));
        let title = ltr(&display_name(tree, node));
        self.selection = format!("{metadata}  ·  {detail}");
        self.selection_info = Some(Selection { title, path: ltr(&detail), meta: metadata, kind, tint, directory, owner, copies });
        self.selected = Some(node);
        true
    }

    pub fn activate(&mut self, entry: Entry) -> bool {
        match entry {
            Entry::Node(node) => {
                if self.tree().and_then(|tree| tree.nodes.get(node as usize)).is_some_and(|item| item.kind == Kind::Dir) {
                    self.enter_folder(node, true);
                    return true;
                }
                self.select(node);
            }
            Entry::ResultsPage(start) => { self.results_start = start; self.refresh_rows(); }
            group @ (Entry::Group(_) | Entry::Program(_)) => { self.expanded = Some(group); self.results_start = 0; self.refresh_rows(); }
        }
        false
    }

    pub fn activate_row(&mut self, entry: Entry) -> bool {
        if let Entry::Node(node) = entry
            && (self.view == View::Largest || self.expanded.is_some())
            && let Some(item) = self.tree().and_then(|tree| tree.nodes.get(node as usize))
            && item.kind != Kind::Dir && item.parent != NONE
        {
            self.enter_folder(item.parent, self.expanded.is_some());
            self.select(node);
            return true;
        }
        self.activate(entry)
    }

    pub fn up(&mut self) -> bool {
        if self.expanded.take().is_some() {
            self.results_start = 0;
            self.refresh_rows();
            return false;
        }
        let Some(tree) = self.tree() else { return false };
        let parent = tree.nodes[self.current as usize].parent;
        if parent != NONE {
            self.enter_folder(parent, true);
            return true;
        }
        false
    }

    fn refresh_folder(&mut self) {
        self.reset_selection();
        let Some(tree) = self.tree() else { return };
        let (status, name, location, children) = (
            folder_status(tree, self.current),
            ltr(tree.name_of(self.current)),
            tree.path_of(self.current).display().to_string(),
            tree.largest_children(self.current, ROW_LIMIT),
        );
        self.status = status;
        self.current_name = name;
        self.location = location;
        self.folder_children = children;
        self.refresh_legend();
        self.refresh_rows();
    }

    fn refresh_legend(&mut self) {
        let Some(tree) = self.tree() else { return };
        let categories = tree.cats(self.current);
        let mut categories: Vec<_> = categories.into_iter().enumerate().filter(|&(_, bytes)| bytes > 0).collect();
        categories.sort_by_key(|&(_, bytes)| std::cmp::Reverse(bytes));
        self.legend = categories.into_iter().take(5).map(|(index, bytes)| {
            (index, format!("{} {}", i18n::get(&format!("cat.{index}")), format_size(bytes)))
        }).collect();
    }

    pub fn list_back(&self) -> Option<&'static str> {
        match self.expanded {
            Some(Entry::Group(_)) => Some(i18n::get_ref("disk.back.dups")),
            Some(Entry::Program(_)) => Some(i18n::get_ref("disk.back.apps")),
            _ => None,
        }
    }

    pub fn clear_selection(&mut self, caption: String) {
        self.reset_selection();
        self.selection = caption;
    }

    fn refresh_rows(&mut self) {
        let Some(snapshot) = self.snapshot.as_ref() else { return };
        let tree = &snapshot.tree;
        let sized_row = |node: u32, size: u64, total: u64| {
            let item = &tree.nodes[node as usize];
            let tint = tree.dominant(node);
            let sub = if self.view != View::Folder || self.expanded.is_some() {
                if item.parent == NONE { String::new() } else { tree.path_of(item.parent).display().to_string() }
            } else {
                match item.kind {
                    Kind::Dir => i18n::fmt("disk.files", &[&item.files.to_string()]),
                    Kind::Small | Kind::File => i18n::get(&format!("cat.{tint}")),
                }
            };
            Row::new(Entry::Node(node), &display_name(tree, node), &sub, size, total, tint)
        };
        let node_row = |node: u32, total: u64| sized_row(node, tree.nodes[node as usize].size, total);
        let largest = |nodes: &[u32]| nodes.iter().map(|&node| tree.nodes[node as usize].size).max().unwrap_or(0);
        self.rows = match (self.view, self.expanded) {
            (_, Some(Entry::Group(index))) => self.duplicates.as_ref().and_then(|report| report.groups.get(index))
                .map_or_else(Vec::new, |group| result_page(&group.members, self.results_start, |node| node_row(node, group.size))),
            (_, Some(Entry::Program(index))) => self.owners.as_ref().and_then(|owners| owners.list.get(index))
                .map_or_else(Vec::new, |owner| {
                    let total = owner.dirs.iter().map(|&(_, size)| size).max().unwrap_or(0);
                    result_page(&owner.dirs, self.results_start, |(node, size)| sized_row(node, size, total))
                }),
            (View::Folder, _) => {
                let total = tree.nodes[self.current as usize].size;
                self.folder_children.iter().copied().take(ROW_LIMIT).map(|node| node_row(node, total)).collect()
            }
            (View::Largest, _) => {
                let total = largest(&snapshot.largest);
                snapshot.largest.iter().copied().map(|node| node_row(node, total)).collect()
            }
            (View::Duplicates, _) => self.duplicates.as_ref().map_or_else(Vec::new, |report| {
                let total = report.groups.first().map_or(0, dups::Group::wasted);
                report.groups.iter().take(ROW_LIMIT).enumerate().filter_map(|(index, group)| {
                    let &node = group.members.first()?;
                    let bytes = group.wasted();
                    let sub = i18n::fmt("disk.copies.row", &[&group.members.len().to_string(), &format_size(bytes)]);
                    Some(Row::new(Entry::Group(index), tree.name_of(node), &sub, bytes, total, tree.dominant(node)))
                }).collect()
            }),
            (View::Programs, _) => self.owners.as_ref().map_or_else(Vec::new, |owners| {
                let total = owners.list.first().map_or(0, |owner| owner.size);
                owners.list.iter().take(ROW_LIMIT).enumerate().map(|(index, owner)| {
                    let sub = i18n::fmt("disk.folders", &[&owner.dirs.len().to_string()]);
                    Row::new(Entry::Program(index), &owner.name, &sub, owner.size, total, index % 7)
                }).collect()
            }),
        };
    }

    pub fn status_text(&self) -> Cow<'_, str> {
        if let Some((_, text)) = &self.hover { return Cow::Borrowed(text); }
        if self.selection_info.is_none() && !self.selection.is_empty() {
            return Cow::Borrowed(&self.selection);
        }
        let suffix = if self.view == View::Duplicates && self.duplicates.as_ref().is_some_and(|report| report.incomplete) {
            "native.disk.duplicates.partial"
        } else if self.tree().is_some_and(|tree| tree.incomplete) {
            "disk.partial"
        } else {
            return Cow::Borrowed(&self.status);
        };
        Cow::Owned(format!("{}  ·  {}", self.status, i18n::get_ref(suffix)))
    }

    pub fn empty_text(&self) -> &'static str {
        let Some(tree) = self.tree() else {
            return i18n::get_ref("native.disk.empty");
        };
        i18n::get_ref(match self.view {
            View::Duplicates if self.duplicates.is_none() => "native.disk.duplicates.wait",
            View::Duplicates if self.duplicates.as_ref().is_some_and(|report| report.incomplete) => "native.disk.duplicates.failed",
            View::Programs if self.owners.is_none() => "native.disk.apps.wait",
            _ if tree.incomplete => "disk.partial",
            View::Folder => "native.disk.items.empty",
            View::Largest => "native.disk.largest.empty",
            View::Duplicates => "disk.dups.none",
            View::Programs => "native.disk.apps.empty",
        })
    }
}

fn result_page<T: Copy>(nodes: &[T], start: usize, row: impl FnMut(T) -> Row) -> Vec<Row> {
    let start = start.min(nodes.len());
    let end = start.saturating_add(ROW_LIMIT).min(nodes.len());
    let mut rows = Vec::with_capacity(end - start + 2);
    if start != 0 {
        rows.push(Row::page(start.saturating_sub(ROW_LIMIT), "native.disk.results.previous"));
    }
    rows.extend(nodes[start..end].iter().copied().map(row));
    if end < nodes.len() {
        rows.push(Row::page(end, "native.disk.results.next"));
    }
    rows
}

fn folder_status(tree: &Tree, current: u32) -> String {
    let node = &tree.nodes[current as usize];
    i18n::fmt("native.disk.files", &[&node.files.to_string(), &format_size(node.size)])
}

pub fn display_name(tree: &Tree, node: u32) -> Cow<'_, str> {
    let item = &tree.nodes[node as usize];
    if item.kind != Kind::Small { Cow::Borrowed(tree.name_of(node)) }
    else if item.files == 1 { Cow::Borrowed(i18n::get_ref("native.disk.small.one")) }
    else { Cow::Owned(i18n::fmt("native.disk.small", &[&item.files.to_string()])) }
}

fn percent(part: u64, total: u64) -> String {
    if total == 0 { "0%".into() } else { format!("{:.1}%", part as f64 * 100.0 / total as f64) }
}

pub fn folder_menu_limits(rows: usize, parents: usize, children: usize) -> (usize, usize) {
    let room = rows.saturating_sub(1);
    let children = children.min(room.saturating_sub(parents).max(4));
    let left = room.saturating_sub(children);
    (if parents <= left { parents } else { left.saturating_sub(1).max(2).min(parents) }, children)
}

#[cfg(test)]
mod tests {
    use super::folder_menu_limits;

    #[test]
    fn folder_menus_fit_the_screen() {
        assert_eq!(folder_menu_limits(22, 3, 12), (3, 12));
        assert_eq!(folder_menu_limits(22, 0, 12), (0, 12));
        assert_eq!(folder_menu_limits(22, 15, 12), (15, 6));
        assert_eq!(folder_menu_limits(22, 60, 12), (16, 4));
        for rows in 8..40 {
            for parents in 0..70 {
                for children in 0..=12 {
                    let (kept, shown) = folder_menu_limits(rows, parents, children);
                    let used = kept + usize::from(kept < parents) + 1 + shown;
                    assert!(used <= rows && kept <= parents && shown <= children && kept >= parents.min(2), "{rows} {parents} {children}");
                }
            }
        }
    }
}

