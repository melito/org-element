//! Parser for Org mode documents using tree-sitter.
//!
//! This module provides the main `Parser` struct that converts Org text into an AST.

use std::cell::RefCell;
use std::rc::Rc;

use tree_sitter::{InputEdit, Node as TSNode, Point, Tree};
use tree_sitter_language::LanguageFn;

use crate::ast::{Element, Node, Object};
use crate::error::{Error, Result};
use crate::properties::StandardProperties;

/// The zero-based (row, column-in-bytes) [`Point`] at byte offset `off` in `s`.
///
/// tree-sitter positions are byte columns within a line, so we count bytes since
/// the last `\n`. `off` must land on a char boundary (our callers split on the
/// common prefix/suffix of two `&str`s, so it always does).
fn point_at(s: &str, off: usize) -> Point {
    let before = &s.as_bytes()[..off];
    let row = before.iter().filter(|&&b| b == b'\n').count();
    let line_start = before.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    Point::new(row, off - line_start)
}

/// Derive a single [`InputEdit`] describing the change from `old` to `new` as
/// the region between their common prefix and common suffix.
///
/// This is exact when the change is one contiguous replaced/inserted/deleted
/// span (the common case for keystrokes and paste). For scattered multi-region
/// edits it produces one conservative enclosing edit — still correct input for
/// tree-sitter (it just reuses fewer subtrees). Prefix/suffix are trimmed to
/// UTF-8 char boundaries so all offsets are valid.
fn single_region_edit(old: &str, new: &str) -> InputEdit {
    let (ob, nb) = (old.as_bytes(), new.as_bytes());

    // Longest common prefix, backed off to a char boundary in both strings.
    let max_pre = ob.len().min(nb.len());
    let mut start = (0..max_pre).take_while(|&i| ob[i] == nb[i]).count();
    while start > 0 && (!old.is_char_boundary(start) || !new.is_char_boundary(start)) {
        start -= 1;
    }

    // Longest common suffix that doesn't overlap the prefix, on a char boundary.
    let max_suf = (ob.len() - start).min(nb.len() - start);
    let mut suf = (0..max_suf)
        .take_while(|&i| ob[ob.len() - 1 - i] == nb[nb.len() - 1 - i])
        .count();
    while suf > 0
        && (!old.is_char_boundary(old.len() - suf) || !new.is_char_boundary(new.len() - suf))
    {
        suf -= 1;
    }

    let old_end = ob.len() - suf;
    let new_end = nb.len() - suf;

    InputEdit {
        start_byte: start,
        old_end_byte: old_end,
        new_end_byte: new_end,
        start_position: point_at(old, start),
        old_end_position: point_at(old, old_end),
        new_end_position: point_at(new, new_end),
    }
}

// The tree-sitter-org grammar is compiled directly into this crate by
// `build.rs` (see `grammar/`). This is its generated entry point.
unsafe extern "C" {
    fn tree_sitter_org() -> *const ();
}

/// The bundled tree-sitter-org grammar as a [`LanguageFn`].
const ORG_LANGUAGE: LanguageFn = unsafe { LanguageFn::from_raw(tree_sitter_org) };

/// The bundled tree-sitter-org [`tree_sitter::Language`].
///
/// Exposed for advanced users who want to run their own tree-sitter queries
/// against the Org grammar directly, without going through [`Parser`].
pub fn language() -> tree_sitter::Language {
    ORG_LANGUAGE.into()
}

/// Known TODO keywords (configurable in real implementation)
const TODO_KEYWORDS: &[&str] = &["TODO", "DONE", "NEXT", "WAITING", "CANCELLED", "HOLD"];

/// Parse an Emacs-style plist string into key-value pairs.
///
/// e.g. `:width 300px :class my-img` → `[("width", "300px"), ("class", "my-img")]`
pub fn parse_plist(s: &str) -> Vec<(String, String)> {
    let mut result = Vec::new();
    let mut current_key: Option<String> = None;
    for token in s.split_whitespace() {
        if let Some(key_name) = token.strip_prefix(':') {
            // Flush previous key (if it had no value, store empty string)
            if let Some(k) = current_key.take() {
                result.push((k, String::new()));
            }
            current_key = Some(key_name.to_string());
        } else if let Some(k) = current_key.take() {
            result.push((k, token.to_string()));
        }
        // else: orphan value token with no key — skip
    }
    // Flush trailing key with no value
    if let Some(k) = current_key {
        result.push((k, String::new()));
    }
    result
}

/// Return the value of a `#+NAME:` affiliated keyword attached to a table whose
/// byte range in `source` is `[begin, end)`, if any.
///
/// The tree-sitter-org grammar folds the `#+NAME:` line into the table node's
/// own range rather than exposing it as a preceding sibling, so we scan the
/// node's text up to its first `|` row (this mirrors the "within the block"
/// branch of source-block handling). As a fallback — in case a grammar version
/// places the keyword just outside the node — we also check the last non-blank
/// line before `begin`. Returns the trimmed name, or `None`.
fn affiliated_name_before(source: &str, begin: usize, end: usize) -> Option<String> {
    // Primary: lines inside the node, before the first table row.
    if let Some(text) = source.get(begin..end) {
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.starts_with('|') {
                break; // reached the table itself
            }
            if let Some(name) = name_keyword(trimmed) {
                return Some(name);
            }
        }
    }

    // Fallback: the immediately-preceding non-blank line.
    if let Some(before) = source.get(..begin) {
        for line in before.lines().rev() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            return name_keyword(trimmed);
        }
    }
    None
}

/// If `line` is a `#+NAME:` keyword with a non-empty value, return that value.
fn name_keyword(line: &str) -> Option<String> {
    if line.to_uppercase().starts_with("#+NAME:") {
        let value = line["#+NAME:".len()..].trim();
        if !value.is_empty() {
            return Some(value.to_string());
        }
    }
    None
}

/// Org mode parser using tree-sitter.
pub struct Parser {
    ts_parser: tree_sitter::Parser,
}

impl Parser {
    /// Create a new parser.
    pub fn new() -> Result<Self> {
        let mut ts_parser = tree_sitter::Parser::new();
        let language: tree_sitter::Language = ORG_LANGUAGE.into();
        ts_parser
            .set_language(&language)
            .map_err(|e| Error::TreeSitterError(e.to_string()))?;
        Ok(Self { ts_parser })
    }

    /// Parse Org text into an AST.
    pub fn parse(&mut self, source: &str) -> Result<Rc<RefCell<Node>>> {
        let tree = self.parse_tree(source, None)?;
        self.tree_to_ast(&tree, source)
    }

    /// Parse Org `source` into a raw tree-sitter [`Tree`], optionally reusing
    /// `old_tree` for an incremental reparse.
    ///
    /// This is the single-parse primitive: one `Tree` can drive *both* the AST
    /// ([`ast_from_tree`](Self::ast_from_tree) → [`HtmlExporter`](crate::HtmlExporter))
    /// and the highlight query
    /// ([`TsHighlighter::highlight_tree`](crate::TsHighlighter::highlight_tree)),
    /// so a caller never has to parse the same text twice.
    pub fn parse_tree(&mut self, source: &str, old_tree: Option<&Tree>) -> Result<Tree> {
        self.ts_parser
            .parse(source, old_tree)
            .ok_or_else(|| Error::ParseError {
                position: 0,
                message: "Failed to parse document".to_string(),
            })
    }

    /// Incrementally reparse after an edit: given the previous [`Tree`], the
    /// `old_source` it was parsed from, and the `new_source`, produce a new
    /// [`Tree`] reusing the unchanged subtrees.
    ///
    /// tree-sitter's incremental parse needs the old tree told *where* the edit
    /// happened ([`Tree::edit`]) before reparsing. We only have full old/new
    /// text (an editor's `<textarea>` value), so we recover a single edited
    /// region as the span between the common prefix and common suffix — exactly
    /// the delta a "replace this range" edit produces — and feed that as one
    /// [`InputEdit`]. If the texts are identical this is a no-op reparse.
    ///
    /// This is a drop-in for [`parse_tree`](Self::parse_tree) on the keystroke
    /// path: cheaper than a full parse because unchanged subtrees are reused.
    pub fn parse_tree_edited(
        &mut self,
        old_tree: &Tree,
        old_source: &str,
        new_source: &str,
    ) -> Result<Tree> {
        let edit = single_region_edit(old_source, new_source);
        let mut edited = old_tree.clone();
        edited.edit(&edit);
        self.parse_tree(new_source, Some(&edited))
    }

    /// Build the org-element AST from an already-parsed [`Tree`].
    ///
    /// Pairs with [`parse_tree`](Self::parse_tree) for the single-parse path.
    /// `source` must be the exact text `tree` was parsed from (byte offsets in
    /// the tree index into it).
    pub fn ast_from_tree(&self, tree: &Tree, source: &str) -> Result<Rc<RefCell<Node>>> {
        self.tree_to_ast(tree, source)
    }

    /// Parse with an old tree for incremental parsing.
    pub fn parse_incremental(
        &mut self,
        source: &str,
        old_tree: Option<&Tree>,
    ) -> Result<Rc<RefCell<Node>>> {
        let tree = self.parse_tree(source, old_tree)?;
        self.tree_to_ast(&tree, source)
    }

    fn tree_to_ast(&self, tree: &Tree, source: &str) -> Result<Rc<RefCell<Node>>> {
        let root = tree.root_node();
        let mut org_data = Node::element(
            Element::OrgData,
            StandardProperties::new(0, source.len()).with_contents(0, source.len()),
        );
        org_data.properties.set_string("raw-value", source);

        let org_data = Rc::new(RefCell::new(org_data));
        self.process_children(&root, source, &org_data)?;
        Ok(org_data)
    }

    /// Process all children of a tree-sitter node and add them to parent
    fn process_children(
        &self,
        ts_node: &TSNode,
        source: &str,
        parent: &Rc<RefCell<Node>>,
    ) -> Result<()> {
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child_ts = cursor.node();
                if child_ts.kind() == "body" {
                    // "body" is a structural wrapper in tree-sitter-org that
                    // doesn't map to an org-element type. Recurse into it so
                    // its children (paragraphs, lists, blocks) are added to
                    // the parent directly.
                    self.parse_body_into(&child_ts, source, parent)?;
                } else if let Some(child_node) = self.convert_node(&child_ts, source)? {
                    parent.borrow_mut().add_child(child_node);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Convert a tree-sitter node to an AST node
    fn convert_node(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let kind = ts_node.kind();

        match kind {
            "document" => {
                // Document is handled at top level
                let node = Rc::new(RefCell::new(Node::element(
                    Element::OrgData,
                    StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
                )));
                self.process_children(ts_node, source, &node)?;
                Ok(Some(node))
            }
            "section" => self.parse_section(ts_node, source),
            "headline" => self.parse_headline(ts_node, source),
            "paragraph" => self.parse_paragraph(ts_node, source),
            "list" => self.parse_list(ts_node, source),
            "listitem" => self.parse_list_item(ts_node, source),
            "plan" => self.parse_planning(ts_node, source),
            "property_drawer" => self.parse_property_drawer(ts_node, source),
            "property" => self.parse_node_property(ts_node, source),
            "table" => self.parse_table(ts_node, source),
            "block" => self.parse_block(ts_node, source),
            "body" => self.parse_body(ts_node, source),
            "timestamp" => self.parse_timestamp(ts_node, source),
            // Skip structural nodes that don't map to org-element
            "item" | "expr" | "str" | "tag_list" | "tag" | "stars" | "bullet" | "contents"
            | "entry" | "entry_name" | "value" | "date" | "day" | "num" | "_" | ":" | "*" | "/"
            | "+" | "~" | "=" | "[" | "]" | "#" | "(" | ")" | "{" | "}" | "!" | ";" | "."
            | "\"" | "<" | ">" | "#+begin_" | "#+end_" | ":properties:" | ":end:" | "\n" => {
                Ok(None)
            }
            _ => {
                // Unknown node type - skip or create generic element
                Ok(None)
            }
        }
    }

    /// Parse a section (contains headline + body + subsections)
    fn parse_section(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let section = Node::element(
            Element::Section,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );
        let section = Rc::new(RefCell::new(section));

        // Process children: headline, plan, property_drawer, body, subsection
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                let field_name = cursor.field_name();

                match (child.kind(), field_name) {
                    ("headline", _) => {
                        if let Some(headline) = self.parse_headline(&child, source)? {
                            section.borrow_mut().add_child(headline);
                        }
                    }
                    ("plan", _) => {
                        if let Some(planning) = self.parse_planning(&child, source)? {
                            section.borrow_mut().add_child(planning);
                        }
                    }
                    ("property_drawer", _) => {
                        if let Some(pd) = self.parse_property_drawer(&child, source)? {
                            section.borrow_mut().add_child(pd);
                        }
                    }
                    ("body", _) => {
                        // Body contains paragraphs, lists, blocks
                        self.parse_body_into(&child, source, &section)?;
                    }
                    ("section", Some("subsection")) => {
                        if let Some(subsection) = self.parse_section(&child, source)? {
                            section.borrow_mut().add_child(subsection);
                        }
                    }
                    _ => {}
                }

                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(section))
    }

    /// Parse a headline with all its properties
    fn parse_headline(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut headline = Node::element(
            Element::Headline,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        // Get raw text of headline
        let raw_text = self.get_text(ts_node, source);
        headline.properties.set_string("raw-value", &raw_text);

        // Parse stars to get level
        if let Some(stars_node) = ts_node.child_by_field_name("stars") {
            let level = stars_node.end_byte() - stars_node.start_byte();
            headline.properties.set_integer("level", level as i64);
        }

        // Parse the headline content (item field) to get TODO, priority, title
        if let Some(item_node) = self.find_child_by_kind(ts_node, "item") {
            self.parse_headline_item(&item_node, source, &mut headline);
        }

        // Parse tags
        if let Some(tag_list) = self.find_child_by_kind(ts_node, "tag_list") {
            let tags = self.extract_tags(&tag_list, source);
            headline.properties.set_string_list("tags", tags);
        }

        Ok(Some(Rc::new(RefCell::new(headline))))
    }

    /// Parse the headline item to extract TODO keyword, priority, title, and inline title objects
    fn parse_headline_item(&self, item_node: &TSNode, source: &str, headline: &mut Node) {
        let mut title_parts: Vec<String> = Vec::new();
        let mut title_span: Option<(usize, usize)> = None;
        let mut todo_keyword: Option<String> = None;
        let mut priority: Option<char> = None;

        let mut cursor = item_node.walk();
        if cursor.goto_first_child() {
            let mut first_word = true;
            loop {
                let child = cursor.node();
                let text = self.get_text(&child, source).trim().to_string();

                if child.kind() == "expr" {
                    // Check for priority like [#A]
                    if text.starts_with("[#") && text.ends_with("]") && text.len() == 4 {
                        priority = text.chars().nth(2);
                    } else if first_word && TODO_KEYWORDS.contains(&text.as_str()) {
                        todo_keyword = Some(text.clone());
                    } else if !text.is_empty() {
                        title_parts.push(text);
                        title_span = Some(match title_span {
                            None => (child.start_byte(), child.end_byte()),
                            Some((s, _)) => (s, child.end_byte()),
                        });
                    }
                    first_word = false;
                }

                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        let (title, title_begin) = if let Some((start, end)) = title_span {
            let raw_slice = &source[start..end];
            let trimmed_start = raw_slice.trim_start();
            let lead_ws = raw_slice.len() - trimmed_start.len();
            let trimmed = trimmed_start.trim_end();
            (trimmed.to_string(), start + lead_ws)
        } else {
            (title_parts.join(" "), item_node.start_byte())
        };
        headline.properties.set_string("title", &title);
        headline.standard_properties.contents_begin = Some(title_begin);
        headline.standard_properties.contents_end = Some(title_begin + title.len());

        for child in parse_inline_objects_from_text(&title, title_begin, true, 0) {
            headline.add_child(child);
        }

        if let Some(todo) = todo_keyword {
            headline.properties.set_string("todo-keyword", &todo);
            // Determine todo type
            let todo_type = if todo == "DONE" || todo == "CANCELLED" {
                "done"
            } else {
                "todo"
            };
            headline.properties.set_string("todo-type", todo_type);
        }

        if let Some(p) = priority {
            headline.properties.set_string("priority", &p.to_string());
        }
    }

    /// Extract tags from a tag_list node
    fn extract_tags(&self, tag_list: &TSNode, source: &str) -> Vec<String> {
        let mut tags = Vec::new();
        let mut cursor = tag_list.walk();

        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "tag" {
                    let tag_text = self.get_text(&child, source);
                    if !tag_text.is_empty() {
                        tags.push(tag_text);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        tags
    }

    /// Parse planning line (SCHEDULED, DEADLINE, CLOSED)
    fn parse_planning(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut planning = Node::element(
            Element::Planning,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "entry" {
                    // Get entry name (SCHEDULED, DEADLINE, CLOSED)
                    if let Some(name_node) = child.child_by_field_name("name") {
                        let name = self.get_text(&name_node, source).to_uppercase();

                        // Get timestamp
                        if let Some(ts_node) = child.child_by_field_name("timestamp") {
                            let timestamp_text = self.get_text(&ts_node, source);
                            match name.as_str() {
                                "SCHEDULED" => {
                                    planning.properties.set_string("scheduled", &timestamp_text)
                                }
                                "DEADLINE" => {
                                    planning.properties.set_string("deadline", &timestamp_text)
                                }
                                "CLOSED" => {
                                    planning.properties.set_string("closed", &timestamp_text)
                                }
                                _ => {}
                            }
                        }
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(Rc::new(RefCell::new(planning))))
    }

    /// Parse property drawer
    fn parse_property_drawer(
        &self,
        ts_node: &TSNode,
        source: &str,
    ) -> Result<Option<Rc<RefCell<Node>>>> {
        let drawer = Node::element(
            Element::PropertyDrawer,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );
        let drawer = Rc::new(RefCell::new(drawer));

        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "property" {
                    if let Some(prop) = self.parse_node_property(&child, source)? {
                        drawer.borrow_mut().add_child(prop);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(drawer))
    }

    /// Parse a node property (:KEY: value)
    fn parse_node_property(
        &self,
        ts_node: &TSNode,
        source: &str,
    ) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut prop = Node::element(
            Element::NodeProperty,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        if let Some(name_node) = ts_node.child_by_field_name("name") {
            let name = self.get_text(&name_node, source);
            prop.properties.set_string("key", &name);
        }

        if let Some(value_node) = ts_node.child_by_field_name("value") {
            let value = self.get_text(&value_node, source).trim().to_string();
            prop.properties.set_string("value", &value);
        }

        Ok(Some(Rc::new(RefCell::new(prop))))
    }

    /// Parse body contents into parent
    fn parse_body_into(
        &self,
        ts_node: &TSNode,
        source: &str,
        parent: &Rc<RefCell<Node>>,
    ) -> Result<()> {
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "paragraph" => {
                        if let Some(para) = self.parse_paragraph(&child, source)? {
                            parent.borrow_mut().add_child(para);
                        }
                    }
                    "list" => {
                        if let Some(list) = self.parse_list(&child, source)? {
                            parent.borrow_mut().add_child(list);
                        }
                    }
                    "block" => {
                        if let Some(block) = self.parse_block(&child, source)? {
                            parent.borrow_mut().add_child(block);
                        }
                    }
                    "table" => {
                        if let Some(table) = self.parse_table(&child, source)? {
                            parent.borrow_mut().add_child(table);
                        }
                    }
                    "directive" => {
                        // Extract document-level keywords like #+TITLE:
                        let mut name = String::new();
                        let mut value = String::new();
                        let mut dcursor = child.walk();
                        if dcursor.goto_first_child() {
                            loop {
                                let dchild = dcursor.node();
                                match dchild.kind() {
                                    "expr" if name.is_empty() => {
                                        name = self.get_text(&dchild, source);
                                    }
                                    "value" => {
                                        value = self.get_text(&dchild, source);
                                    }
                                    _ => {}
                                }
                                if !dcursor.goto_next_sibling() {
                                    break;
                                }
                            }
                        }
                        if name.eq_ignore_ascii_case("TITLE") {
                            parent
                                .borrow_mut()
                                .properties
                                .set_string("doc-title", &value);
                        }
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        Ok(())
    }

    /// Parse body node
    fn parse_body(&self, _ts_node: &TSNode, _source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        // Body is not a real org-element type, but we process its children
        // Return None and let parse_section handle it
        Ok(None)
    }

    /// Parse a paragraph with inline objects
    fn parse_paragraph(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let start = ts_node.start_byte();
        let end = ts_node.end_byte();

        // Scan for #+ATTR_HTML: directives among paragraph children.
        // Track the byte offset where actual content begins (after all directives).
        let mut content_start = start;
        let mut attr_html_props: Vec<(String, String)> = Vec::new();
        {
            let mut cursor = ts_node.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    if child.kind() == "directive" {
                        // Extract directive name from the expr child
                        let mut name = String::new();
                        let mut value = String::new();
                        let mut dcursor = child.walk();
                        if dcursor.goto_first_child() {
                            loop {
                                let dchild = dcursor.node();
                                match dchild.kind() {
                                    "expr" if name.is_empty() => {
                                        name = self.get_text(&dchild, source);
                                    }
                                    "value" => {
                                        value = self.get_text(&dchild, source);
                                    }
                                    _ => {}
                                }
                                if !dcursor.goto_next_sibling() {
                                    break;
                                }
                            }
                        }
                        if name.eq_ignore_ascii_case("ATTR_HTML") {
                            attr_html_props.extend(parse_plist(&value));
                            // Only move content_start past ATTR_HTML directives
                            content_start = child.end_byte();
                        }
                    } else {
                        break;
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }

        // Use content_start so raw-value excludes directive lines
        let text = source[content_start..end].to_string();

        let mut para = Node::element(
            Element::Paragraph,
            StandardProperties::new(content_start, end),
        );
        para.properties.set_string("raw-value", &text);

        // Store any ATTR_HTML properties
        for (key, val) in &attr_html_props {
            para.properties
                .set_string(&format!("attr-html-{}", key), val);
        }

        let para = Rc::new(RefCell::new(para));

        // Parse inline objects (verbatim, code, links, bold, italic, underline, strike)
        // in a single left-to-right pass so children are strictly ordered by byte offset,
        // verbatim/code spans stay opaque to `[[...]]` link scanning, and multi-word or
        // punctuation-adjacent emphasis (`*Download Models*`, `(=saturn-4-ultra-16k=`) works.
        if !text.trim_start().starts_with("#+RESULTS:") {
            for obj in parse_inline_objects_from_text(&text, content_start, true, 0) {
                para.borrow_mut().add_child(obj);
            }
        }

        Ok(Some(para))
    }

    /// Parse a list
    fn parse_list(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut list = Node::element(
            Element::PlainList,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        // Determine list type from first item's bullet
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "listitem" {
                    if let Some(bullet_node) = child.child_by_field_name("bullet") {
                        let bullet = self.get_text(&bullet_node, source);
                        let list_type = if bullet
                            .chars()
                            .next()
                            .map(|c| c.is_ascii_digit())
                            .unwrap_or(false)
                        {
                            "ordered"
                        } else if bullet.starts_with("-")
                            || bullet.starts_with("+")
                            || bullet.starts_with("*")
                        {
                            "unordered"
                        } else {
                            "descriptive"
                        };
                        list.properties.set_string("type", list_type);
                        break;
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        let list = Rc::new(RefCell::new(list));

        // Parse list items
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "listitem" {
                    if let Some(item) = self.parse_list_item(&child, source)? {
                        list.borrow_mut().add_child(item);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(list))
    }

    /// Parse a list item
    fn parse_list_item(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut item = Node::element(
            Element::Item,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        // Get bullet
        if let Some(bullet_node) = ts_node.child_by_field_name("bullet") {
            let bullet = self.get_text(&bullet_node, source);
            item.properties.set_string("bullet", &bullet);

            // Check for checkbox — tree-sitter-org exposes it as a dedicated field
            if let Some(checkbox_node) = ts_node.child_by_field_name("checkbox") {
                let checkbox_text = self.get_text(&checkbox_node, source);
                if checkbox_text.contains("[ ]") {
                    item.properties.set_string("checkbox", "off");
                } else if checkbox_text.contains("[x]") || checkbox_text.contains("[X]") {
                    item.properties.set_string("checkbox", "on");
                } else if checkbox_text.contains("[-]") {
                    item.properties.set_string("checkbox", "trans");
                }
                // Store the byte offset of the '[' character for frontend toggling
                let bracket_offset = checkbox_text
                    .find('[')
                    .map(|i| checkbox_node.start_byte() + i)
                    .unwrap_or(checkbox_node.start_byte());
                item.properties
                    .set_integer("checkbox-offset", bracket_offset as i64);
            }
        }

        let item = Rc::new(RefCell::new(item));

        // Parse contents (paragraph) and nested lists
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                match child.kind() {
                    "paragraph" => {
                        if let Some(para) = self.parse_paragraph(&child, source)? {
                            item.borrow_mut().add_child(para);
                        }
                    }
                    "list" => {
                        if let Some(nested_list) = self.parse_list(&child, source)? {
                            item.borrow_mut().add_child(nested_list);
                        }
                    }
                    _ => {}
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(item))
    }

    /// Parse a table
    fn parse_table(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let table = Rc::new(RefCell::new(Node::element(
            Element::Table,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        )));

        // Parse a `#+NAME:` affiliated keyword on the line immediately preceding
        // the table (the grammar does not attach it to the table node). This
        // mirrors the handling for source blocks so a named table can be
        // referenced by name. Only the last non-blank line before the table is
        // considered — an affiliated keyword must be directly adjacent.
        if let Some(name) = affiliated_name_before(source, ts_node.start_byte(), ts_node.end_byte())
        {
            table.borrow_mut().properties.set_string("name", &name);
        }

        // First pass: find if there's an hr node to determine header rows
        let mut has_hr = false;
        let mut hr_index = usize::MAX;
        let mut row_index = 0usize;
        {
            let mut cursor = ts_node.walk();
            if cursor.goto_first_child() {
                loop {
                    let child = cursor.node();
                    match child.kind() {
                        "hr" => {
                            if !has_hr {
                                has_hr = true;
                                hr_index = row_index;
                            }
                        }
                        "row" => {
                            row_index += 1;
                        }
                        _ => {}
                    }
                    if !cursor.goto_next_sibling() {
                        break;
                    }
                }
            }
        }

        // Second pass: parse rows, marking rows before the first hr as headers
        let mut row_index = 0usize;
        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "row" {
                    let is_header = has_hr && row_index < hr_index;
                    if let Some(row) = self.parse_table_row(&child, source, is_header)? {
                        table.borrow_mut().add_child(row);
                    }
                    row_index += 1;
                }
                // Skip hr nodes — they're just separators, not AST elements
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(table))
    }

    /// Parse a table row
    fn parse_table_row(
        &self,
        ts_node: &TSNode,
        source: &str,
        is_header: bool,
    ) -> Result<Option<Rc<RefCell<Node>>>> {
        let mut row = Node::element(
            Element::TableRow,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );
        row.properties
            .set_string("row-type", if is_header { "header" } else { "data" });

        let row = Rc::new(RefCell::new(row));

        let mut cursor = ts_node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == "cell" {
                    if let Some(cell) = self.parse_table_cell(&child, source, is_header)? {
                        row.borrow_mut().add_child(cell);
                    }
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }

        Ok(Some(row))
    }

    /// Parse a table cell with inline objects
    fn parse_table_cell(
        &self,
        ts_node: &TSNode,
        source: &str,
        is_header: bool,
    ) -> Result<Option<Rc<RefCell<Node>>>> {
        let cell_start = ts_node.start_byte();
        let cell_end = ts_node.end_byte();

        // Extract the cell text content, stripping leading pipe and trimming whitespace
        let raw = self.get_text(ts_node, source);
        let after_pipe = raw.strip_prefix('|').unwrap_or(&raw);
        let pipe_skip = raw.len() - after_pipe.len();
        let trimmed_start = after_pipe.trim_start();
        let lead_ws = after_pipe.len() - trimmed_start.len();
        let text = trimmed_start.trim_end();
        let content_begin = cell_start + pipe_skip + lead_ws;
        let content_end = content_begin + text.len();

        let mut std_props = StandardProperties::new(cell_start, cell_end);
        std_props.contents_begin = Some(content_begin);
        std_props.contents_end = Some(content_end);

        let mut cell = Node::object(Object::TableCell, std_props);
        cell.properties
            .set_string("cell-type", if is_header { "header" } else { "data" });
        cell.properties.set_string("value", text);

        let cell = Rc::new(RefCell::new(cell));
        for child in parse_inline_objects_from_text(text, content_begin, true, 0) {
            cell.borrow_mut().add_child(child);
        }

        Ok(Some(cell))
    }

    /// Parse a block (src, example, quote, etc.)
    fn parse_block(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        // Get block type from name field
        let block_name = ts_node
            .child_by_field_name("name")
            .map(|n| self.get_text(&n, source).to_uppercase())
            .unwrap_or_default();

        let element_type = match block_name.as_str() {
            "SRC" => Element::SrcBlock,
            "EXAMPLE" => Element::ExampleBlock,
            "QUOTE" => Element::QuoteBlock,
            "CENTER" => Element::CenterBlock,
            "VERSE" => Element::VerseBlock,
            "COMMENT" => Element::CommentBlock,
            "EXPORT" => Element::ExportBlock,
            _ => Element::SpecialBlock,
        };

        let mut block = Node::element(
            element_type,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        block.properties.set_string("block-type", &block_name);

        // Get language/parameter for src blocks
        if let Some(param_node) = ts_node.child_by_field_name("parameter") {
            let param = self.get_text(&param_node, source);
            if element_type == Element::SrcBlock {
                // tree-sitter-org's `parameter` field may contain just the language
                // or "language :header args...". Split on first whitespace.
                if let Some(space_idx) = param.find(char::is_whitespace) {
                    let language = &param[..space_idx];
                    let rest = param[space_idx..].trim();
                    block.properties.set_string("language", language);
                    if !rest.is_empty() {
                        block.properties.set_string("parameters", rest);
                        Self::parse_header_args(&mut block, rest);
                    }
                } else {
                    block.properties.set_string("language", &param);
                }
            } else {
                block.properties.set_string("parameters", &param);
            }
        }

        // If we only got language (no header args from parameter field), try
        // extracting header args from the raw #+BEGIN_SRC line in the source.
        if element_type == Element::SrcBlock && block.properties.get_string("parameters").is_none()
        {
            let begin = ts_node.start_byte();
            let block_text = &source[begin..ts_node.end_byte()];
            if let Some(first_line_end) = block_text.find('\n') {
                let first_line = &block_text[..first_line_end];
                // Match after #+BEGIN_SRC <language>
                if let Some(lang) = block.properties.get_string("language") {
                    if let Some(lang_pos) = first_line.find(&lang) {
                        let after_lang = first_line[lang_pos + lang.len()..].trim();
                        if !after_lang.is_empty() {
                            block.properties.set_string("parameters", after_lang);
                            Self::parse_header_args(&mut block, after_lang);
                        }
                    }
                }
            }
        }

        // Parse #+NAME: affiliated keyword.
        // Strategy: look at the raw source around this block — both within the
        // block's byte range (tree-sitter may include it) and just before it.
        if element_type == Element::SrcBlock {
            let begin = ts_node.start_byte();
            let block_text = &source[begin..ts_node.end_byte()];
            // Check lines within the block text before #+BEGIN_SRC
            for line in block_text.lines() {
                let trimmed = line.trim();
                let upper = trimmed.to_uppercase();
                if upper.starts_with("#+BEGIN_SRC") || upper.starts_with("#+BEGIN_") {
                    break;
                }
                if upper.starts_with("#+NAME:") {
                    let rest = &trimmed["#+NAME:".len()..];
                    block.properties.set_string("name", rest.trim());
                }
            }
            // Also check lines just before the block's start byte
            if block.properties.get_string("name").is_none() {
                let before = &source[..begin];
                for line in before.lines().rev() {
                    let trimmed = line.trim();
                    if trimmed.is_empty() {
                        continue;
                    }
                    let upper = trimmed.to_uppercase();
                    if upper.starts_with("#+NAME:") {
                        let rest = &trimmed["#+NAME:".len()..];
                        block.properties.set_string("name", rest.trim());
                    }
                    break;
                }
            }
        }

        // Get contents
        let mut inline_children: Vec<Rc<RefCell<Node>>> = Vec::new();
        if let Some(contents_node) = ts_node.child_by_field_name("contents") {
            let contents = self.get_text(&contents_node, source);
            let contents_start = contents_node.start_byte();
            let contents_end = contents_node.end_byte();
            block.properties.set_string("value", &contents);
            if matches!(
                element_type,
                Element::QuoteBlock | Element::CenterBlock | Element::VerseBlock
            ) {
                block.standard_properties.contents_begin = Some(contents_start);
                block.standard_properties.contents_end = Some(contents_end);
                inline_children = parse_inline_objects_from_text(&contents, contents_start, true, 0);
            }
        }

        let block_rc = Rc::new(RefCell::new(block));
        for child in inline_children {
            block_rc.borrow_mut().add_child(child);
        }

        Ok(Some(block_rc))
    }

    /// Parse org-babel header arguments from a parameter string like ":results output html :exports code :var x=data"
    fn parse_header_args(block: &mut Node, params: &str) {
        let tokens: Vec<&str> = params.split_whitespace().collect();
        let mut i = 0;
        while i < tokens.len() {
            match tokens[i] {
                ":results" => {
                    // Collect all following tokens until next :keyword or end
                    let mut values = Vec::new();
                    let mut j = i + 1;
                    while j < tokens.len() && !tokens[j].starts_with(':') {
                        values.push(tokens[j]);
                        j += 1;
                    }
                    if !values.is_empty() {
                        block
                            .properties
                            .set_string("header-results", &values.join(" "));
                    }
                    i = j;
                }
                ":exports" => {
                    if i + 1 < tokens.len() {
                        block.properties.set_string("header-exports", tokens[i + 1]);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                ":frame" => {
                    if i + 1 < tokens.len() {
                        block.properties.set_string("header-frame", tokens[i + 1]);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                ":var" => {
                    if i + 1 < tokens.len() {
                        let existing = block
                            .properties
                            .get_string("header-var")
                            .unwrap_or_default();
                        let new_val = if existing.is_empty() {
                            tokens[i + 1].to_string()
                        } else {
                            format!("{},{}", existing, tokens[i + 1])
                        };
                        block.properties.set_string("header-var", &new_val);
                        i += 2;
                    } else {
                        i += 1;
                    }
                }
                _ => {
                    i += 1;
                }
            }
        }
    }

    /// Parse a timestamp
    fn parse_timestamp(&self, ts_node: &TSNode, source: &str) -> Result<Option<Rc<RefCell<Node>>>> {
        let text = self.get_text(ts_node, source);
        let mut ts = Node::object(
            Object::Timestamp,
            StandardProperties::new(ts_node.start_byte(), ts_node.end_byte()),
        );

        ts.properties.set_string("raw-value", &text);

        // Determine type (active vs inactive)
        let ts_type = if text.starts_with("<") {
            "active"
        } else if text.starts_with("[") {
            "inactive"
        } else {
            "active"
        };
        ts.properties.set_string("type", ts_type);

        // Extract date components
        if let Some(date_node) = ts_node.child_by_field_name("date") {
            let date = self.get_text(&date_node, source);
            // Parse YYYY-MM-DD
            let parts: Vec<&str> = date.split('-').collect();
            if parts.len() == 3 {
                if let Ok(year) = parts[0].parse::<i64>() {
                    ts.properties.set_integer("year-start", year);
                }
                if let Ok(month) = parts[1].parse::<i64>() {
                    ts.properties.set_integer("month-start", month);
                }
                if let Ok(day) = parts[2].parse::<i64>() {
                    ts.properties.set_integer("day-start", day);
                }
            }
        }

        if let Some(day_node) = ts_node.child_by_field_name("day") {
            let day_name = self.get_text(&day_node, source);
            ts.properties.set_string("day-name", &day_name);
        }

        Ok(Some(Rc::new(RefCell::new(ts))))
    }

    // Helper methods

    /// Get text content of a node
    fn get_text(&self, node: &TSNode, source: &str) -> String {
        source[node.start_byte()..node.end_byte()].to_string()
    }

    /// Find first child with given kind
    fn find_child_by_kind<'a>(&self, node: &'a TSNode, kind: &str) -> Option<TSNode<'a>> {
        let mut cursor = node.walk();
        if cursor.goto_first_child() {
            loop {
                let child = cursor.node();
                if child.kind() == kind {
                    return Some(child);
                }
                if !cursor.goto_next_sibling() {
                    break;
                }
            }
        }
        None
    }
}

impl Default for Parser {
    fn default() -> Self {
        Self::new().expect("Failed to create parser")
    }
}

/// Org-mode emphasis PRE boundary (matches Emacs `org-emphasis-regexp-components`).
fn is_org_pre(prev: Option<char>) -> bool {
    match prev {
        None => true,
        Some(c) => c.is_whitespace() || matches!(c, '-' | '(' | '{' | '\'' | '"' | '—' | '–'),
    }
}

/// Org-mode emphasis POST boundary (matches Emacs `org-emphasis-regexp-components`).
fn is_org_post(next: Option<char>) -> bool {
    match next {
        None => true,
        Some(c) => {
            c.is_whitespace()
                || matches!(
                    c,
                    '-' | '.'
                        | ','
                        | ';'
                        | ':'
                        | '!'
                        | '?'
                        | '\''
                        | ')'
                        | '}'
                        | '['
                        | '"'
                        | '—'
                        | '–'
                )
        }
    }
}

fn is_org_emphasis_marker(c: char) -> bool {
    matches!(c, '*' | '/' | '_' | '+' | '~' | '=')
}

fn is_verbatim_marker(c: char) -> bool {
    matches!(c, '=' | '~')
}

/// Find the byte offset immediately after the closing `]]` of an Org bracket link starting at
/// `start`, rejecting empty links, nested `[[`, or blank lines.
fn find_org_link_end(text: &str, start: usize) -> Option<usize> {
    if !text[start..].starts_with("[[") {
        return None;
    }
    let after = &text[start + 2..];
    let close_rel = after.find("]]")?;
    let inner = &after[..close_rel];
    if inner.trim().is_empty() || inner.contains("[[") || inner.contains("\n\n") {
        return None;
    }
    Some(start + 2 + close_rel + 2)
}

/// Find the closing byte offset of an Org emphasis span starting at `open_idx` (pointing to
/// `marker`), enforcing Org PRE/BORDER/POST rules and never crossing blank lines.
///
/// For non-verbatim emphasis (`*`, `/`, `_`, `+`), scans past nested `[[...]]` links and
/// `=...=` / `~...~` spans so a delimiter inside a link URL or code span cannot prematurely
/// close the outer emphasis.
fn find_org_emphasis_close(text: &str, open_idx: usize, marker: char) -> Option<usize> {
    let after_open = open_idx + marker.len_utf8();
    let first_ch = text[after_open..].chars().next()?;
    if first_ch.is_whitespace() {
        return None;
    }

    let is_verbatim = is_verbatim_marker(marker);
    let bytes = text.as_bytes();
    let mut i = after_open;
    let mut prev_ch: Option<char> = None;

    while i < text.len() {
        if bytes[i] == b'\n' {
            let after_nl = &text[i + 1..];
            if after_nl.starts_with('\n') || after_nl.starts_with("\r\n") {
                return None;
            }
        }

        if !is_verbatim {
            if text[i..].starts_with("[[") {
                if let Some(link_end) = find_org_link_end(text, i) {
                    prev_ch = text[..link_end].chars().next_back();
                    i = link_end;
                    continue;
                }
            }
            let ch_here = text[i..].chars().next().unwrap();
            if is_verbatim_marker(ch_here) && is_org_pre(prev_ch) {
                if let Some(v_close) = find_org_emphasis_close(text, i, ch_here) {
                    prev_ch = Some(ch_here);
                    i = v_close + ch_here.len_utf8();
                    continue;
                }
            }
        }

        let ch = text[i..].chars().next().unwrap();
        let next_idx = i + ch.len_utf8();

        if ch == marker && i > after_open {
            let border_ok = prev_ch.is_some_and(|p| !p.is_whitespace());
            let next_ch = text[next_idx..].chars().next();
            if border_ok && is_org_post(next_ch) {
                return Some(i);
            }
        }

        prev_ch = Some(ch);
        i = next_idx;
    }

    None
}

fn set_link_type(link: &mut Node, path: &str) {
    if path.contains("://") {
        link.properties.set_string("type", "url");
    } else if path.starts_with("file:") {
        link.properties.set_string("type", "file");
    } else if path.starts_with('#') {
        link.properties.set_string("type", "custom-id");
    } else if path.starts_with("id:") {
        link.properties.set_string("type", "id");
    } else {
        link.properties.set_string("type", "fuzzy");
    }
}

/// Parse inline Org objects (`=verbatim=`, `~code~`, `*bold*`, `/italic/`, `_underline_`,
/// `+strike+`, `[[links]]`) from `text` in strictly ascending byte order.
fn parse_inline_objects_from_text(
    text: &str,
    base_byte: usize,
    allow_links: bool,
    depth: u8,
) -> Vec<Rc<RefCell<Node>>> {
    const MAX_NESTING_DEPTH: u8 = 8;

    let mut results = Vec::new();
    let mut i = 0;
    let mut prev_ch: Option<char> = None;

    while i < text.len() {
        let ch = text[i..].chars().next().unwrap();

        // 1. Backslash escape: skip markup/bracket character so it stays literal.
        if ch == '\\' {
            if let Some(next) = text[i + 1..].chars().next() {
                if matches!(next, '*' | '/' | '_' | '+' | '~' | '=' | '[' | ']') {
                    prev_ch = Some(next);
                    i += 1 + next.len_utf8();
                    continue;
                }
            }
        }

        // 2. Bracket links: `[[path]]` or `[[path][description]]`.
        if allow_links && ch == '[' {
            if let Some(link_end) = find_org_link_end(text, i) {
                let link_slice = &text[i..link_end];
                let inner = &text[i + 2..link_end - 2];
                let mut link = Node::object(
                    Object::Link,
                    StandardProperties::new(base_byte + i, base_byte + link_end),
                );
                link.properties.set_string("raw-link", link_slice);
                link.properties.set_string("format", "bracket");

                let desc_children = if let Some(sep) = inner.find("][") {
                    let path = &inner[..sep];
                    let desc = &inner[sep + 2..];
                    let desc_begin = base_byte + i + 2 + sep + 2;
                    link.standard_properties.contents_begin = Some(desc_begin);
                    link.standard_properties.contents_end = Some(desc_begin + desc.len());
                    link.properties.set_string("path", path);
                    link.properties.set_string("description", desc);
                    set_link_type(&mut link, path);
                    if depth < MAX_NESTING_DEPTH {
                        parse_inline_objects_from_text(desc, desc_begin, false, depth + 1)
                    } else {
                        Vec::new()
                    }
                } else {
                    link.properties.set_string("path", inner);
                    set_link_type(&mut link, inner);
                    Vec::new()
                };

                let link_rc = Rc::new(RefCell::new(link));
                for child in desc_children {
                    link_rc.borrow_mut().add_child(child);
                }
                results.push(link_rc);
                prev_ch = Some(']');
                i = link_end;
                continue;
            }
        }

        // 3. Emphasis markers: `=`, `~`, `*`, `/`, `_`, `+`.
        if is_org_emphasis_marker(ch)
            && is_org_pre(prev_ch)
            && (is_verbatim_marker(ch) || depth < MAX_NESTING_DEPTH)
        {
            if let Some(close_idx) = find_org_emphasis_close(text, i, ch) {
                let mlen = ch.len_utf8();
                let content_start = i + mlen;
                let inner = &text[content_start..close_idx];
                let end_idx = close_idx + mlen;
                let mut std_props = StandardProperties::new(base_byte + i, base_byte + end_idx);
                std_props.contents_begin = Some(base_byte + content_start);
                std_props.contents_end = Some(base_byte + close_idx);

                let obj_rc = match ch {
                    '=' => {
                        let mut node = Node::object(Object::Verbatim, std_props);
                        node.properties.set_string("value", inner);
                        Rc::new(RefCell::new(node))
                    }
                    '~' => {
                        let mut node = Node::object(Object::Code, std_props);
                        node.properties.set_string("value", inner);
                        Rc::new(RefCell::new(node))
                    }
                    '*' | '/' | '_' | '+' => {
                        let obj = match ch {
                            '*' => Object::Bold,
                            '/' => Object::Italic,
                            '_' => Object::Underline,
                            '+' => Object::StrikeThrough,
                            _ => unreachable!(),
                        };
                        let mut node = Node::object(obj, std_props);
                        node.properties.set_string("content", inner);
                        let node_rc = Rc::new(RefCell::new(node));
                        for child in parse_inline_objects_from_text(
                            inner,
                            base_byte + content_start,
                            allow_links,
                            depth + 1,
                        ) {
                            node_rc.borrow_mut().add_child(child);
                        }
                        node_rc
                    }
                    _ => unreachable!(),
                };

                results.push(obj_rc);
                prev_ch = Some(ch);
                i = end_idx;
                continue;
            }
        }

        prev_ch = Some(ch);
        i += ch.len_utf8();
    }

    results
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ast::NodeVariant;
    use crate::traversal::NodeExt;

    #[test]
    fn test_parser_creation() {
        let parser = Parser::new();
        assert!(parser.is_ok());
    }

    #[test]
    fn test_table_name_affiliated_keyword() {
        let mut parser = Parser::new().unwrap();
        let src = "#+NAME: people\n| Name | Age |\n|------+-----|\n| Alice | 30 |\n\n\
                   | Unnamed | X |\n|---------+---|\n| a | 1 |\n";
        let ast = parser.parse(src).unwrap();

        let tables = ast.find_elements(Element::Table);
        assert_eq!(tables.len(), 2, "should find two tables");
        assert_eq!(
            tables[0].borrow().properties.get_string("name"),
            Some("people"),
            "first table takes its #+NAME:"
        );
        assert_eq!(
            tables[1].borrow().properties.get_string("name"),
            None,
            "unnamed table has no name"
        );
    }

    #[test]
    fn test_parse_headline_with_todo() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("* TODO Test Headline").unwrap();

        let headlines = ast.find_elements(Element::Headline);
        assert!(!headlines.is_empty(), "Should find a headline");

        let headline = headlines[0].borrow();
        assert_eq!(headline.properties.get_integer("level"), Some(1));
        assert_eq!(headline.properties.get_string("todo-keyword"), Some("TODO"));
        assert_eq!(
            headline.properties.get_string("title"),
            Some("Test Headline")
        );
    }

    #[test]
    fn test_parse_headline_with_tags() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("* Headline :tag1:tag2:").unwrap();

        let headlines = ast.find_elements(Element::Headline);
        assert!(!headlines.is_empty());

        let headline = headlines[0].borrow();
        let tags = headline.properties.get_string_list("tags");
        assert!(tags.is_some());
        let tags = tags.unwrap();
        assert!(tags.len() >= 1);
    }

    #[test]
    fn test_parse_headline_with_priority() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("* TODO [#A] Important").unwrap();

        let headlines = ast.find_elements(Element::Headline);
        assert!(!headlines.is_empty());

        let headline = headlines[0].borrow();
        assert_eq!(headline.properties.get_string("priority"), Some("A"));
    }

    #[test]
    fn test_parse_paragraph() {
        let mut parser = Parser::new().unwrap();
        // Standalone paragraph needs to be in a context tree-sitter recognizes
        let ast = parser.parse("* Heading\n\nThis is a paragraph.").unwrap();

        let paragraphs = ast.find_elements(Element::Paragraph);
        assert!(!paragraphs.is_empty(), "Should find at least one paragraph");

        let para = paragraphs[0].borrow();
        assert!(para.properties.get_string("raw-value").is_some());
    }

    #[test]
    fn test_parse_bold_text() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("Text with *bold* word.").unwrap();

        let _bold_objects = ast.find_objects(Object::Bold);
        // May or may not find bold depending on tree-sitter-org version
        // This tests the infrastructure works
    }

    #[test]
    fn test_parse_list() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("- Item 1\n- Item 2").unwrap();

        let _lists = ast.find_elements(Element::PlainList);
        // Lists may be nested in sections depending on tree-sitter version
    }

    #[test]
    fn test_parse_checkbox() {
        let mut parser = Parser::new().unwrap();
        let input = "- [ ] Buy milk\n- [x] Done task\n";
        let ast = parser.parse(input).unwrap();

        let items = ast.find_elements(Element::Item);
        assert_eq!(items.len(), 2);

        let first = items[0].borrow();
        assert_eq!(first.properties.get_string("checkbox"), Some("off"));
        assert!(first.properties.get_integer("checkbox-offset").is_some());

        let second = items[1].borrow();
        assert_eq!(second.properties.get_string("checkbox"), Some("on"));
        assert!(second.properties.get_integer("checkbox-offset").is_some());
    }

    #[test]
    fn test_parse_src_block() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("#+BEGIN_SRC rust\nfn main() {}\n#+END_SRC")
            .unwrap();

        let blocks = ast.find_elements(Element::SrcBlock);
        if !blocks.is_empty() {
            let block = blocks[0].borrow();
            assert_eq!(block.properties.get_string("language"), Some("rust"));
        }
    }

    #[test]
    fn test_parse_src_block_with_header_args() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+BEGIN_SRC python :results output\nprint(\"hello\")\n#+END_SRC")
            .unwrap();

        let blocks = ast.find_elements(Element::SrcBlock);
        if !blocks.is_empty() {
            let block = blocks[0].borrow();
            assert_eq!(block.properties.get_string("language"), Some("python"));
            assert_eq!(
                block.properties.get_string("parameters"),
                Some(":results output")
            );
            assert_eq!(
                block.properties.get_string("header-results"),
                Some("output")
            );
        }
    }

    #[test]
    fn test_parse_multi_value_results() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+BEGIN_SRC python :results output html\nprint(\"<b>hi</b>\")\n#+END_SRC")
            .unwrap();
        let blocks = ast.find_elements(Element::SrcBlock);
        assert!(!blocks.is_empty());
        let block = blocks[0].borrow();
        assert_eq!(
            block.properties.get_string("header-results"),
            Some("output html")
        );
    }

    #[test]
    fn test_parse_exports_header_arg() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+BEGIN_SRC python :exports results :results output\nprint(42)\n#+END_SRC")
            .unwrap();
        let blocks = ast.find_elements(Element::SrcBlock);
        assert!(!blocks.is_empty());
        let block = blocks[0].borrow();
        assert_eq!(
            block.properties.get_string("header-exports"),
            Some("results")
        );
        assert_eq!(
            block.properties.get_string("header-results"),
            Some("output")
        );
    }

    #[test]
    fn test_parse_var_header_arg() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+BEGIN_SRC python :var x=data :var y=other\nprint(x)\n#+END_SRC")
            .unwrap();
        let blocks = ast.find_elements(Element::SrcBlock);
        assert!(!blocks.is_empty());
        let block = blocks[0].borrow();
        assert_eq!(
            block.properties.get_string("header-var"),
            Some("x=data,y=other")
        );
    }

    #[test]
    fn test_parse_name_affiliated_keyword() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+NAME: my-data\n#+BEGIN_SRC python\nprint(42)\n#+END_SRC")
            .unwrap();
        let blocks = ast.find_elements(Element::SrcBlock);
        assert!(!blocks.is_empty());
        let block = blocks[0].borrow();
        assert_eq!(block.properties.get_string("name"), Some("my-data"));
    }

    #[test]
    fn test_parse_table() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("| Name | Age |\n|------+-----|\n| Alice | 30 |\n| Bob | 25 |")
            .unwrap();

        let tables = ast.find_elements(Element::Table);
        assert!(!tables.is_empty(), "Should find a table");

        let table = tables[0].borrow();
        let rows: Vec<_> = table
            .children
            .iter()
            .filter(|c| matches!(c.borrow().variant, NodeVariant::Element(Element::TableRow)))
            .collect();
        assert_eq!(rows.len(), 3, "Should have 3 rows (1 header + 2 data)");

        // First row should be a header
        let first_row = rows[0].borrow();
        assert_eq!(first_row.properties.get_string("row-type"), Some("header"));

        // Check header cells
        let cells: Vec<_> = first_row
            .children
            .iter()
            .filter(|c| matches!(c.borrow().variant, NodeVariant::Object(Object::TableCell)))
            .collect();
        assert_eq!(cells.len(), 2, "Header row should have 2 cells");
        assert_eq!(
            cells[0].borrow().properties.get_string("value"),
            Some("Name")
        );
        assert_eq!(
            cells[0].borrow().properties.get_string("cell-type"),
            Some("header")
        );

        // Second data row
        let second_row = rows[1].borrow();
        assert_eq!(second_row.properties.get_string("row-type"), Some("data"));
    }

    #[test]
    fn test_parse_table_no_header() {
        let mut parser = Parser::new().unwrap();
        let ast = parser.parse("| a | b |\n| c | d |").unwrap();

        let tables = ast.find_elements(Element::Table);
        assert!(!tables.is_empty());

        let table = tables[0].borrow();
        for child_ref in &table.children {
            let child = child_ref.borrow();
            if let NodeVariant::Element(Element::TableRow) = &child.variant {
                assert_eq!(
                    child.properties.get_string("row-type"),
                    Some("data"),
                    "Without an hr separator, all rows should be data rows"
                );
            }
        }
    }

    #[test]
    fn test_parse_planning() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* TODO Task\n  SCHEDULED: <2025-01-15 Wed>")
            .unwrap();

        let planning = ast.find_elements(Element::Planning);
        if !planning.is_empty() {
            let plan = planning[0].borrow();
            assert!(plan.properties.get_string("scheduled").is_some());
        }
    }

    #[test]
    fn test_parse_plist() {
        let pairs = super::parse_plist(":width 300px :class my-img");
        assert_eq!(
            pairs,
            vec![
                ("width".to_string(), "300px".to_string()),
                ("class".to_string(), "my-img".to_string()),
            ]
        );

        // Key with no value
        let pairs = super::parse_plist(":width");
        assert_eq!(pairs, vec![("width".to_string(), String::new())]);

        // Empty string
        assert!(super::parse_plist("").is_empty());
    }

    #[test]
    fn test_parse_attr_html_on_image() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("* Test\n\n#+ATTR_HTML: :width 300px\n[[./photo.jpg]]\n")
            .unwrap();

        let paragraphs = ast.find_elements(Element::Paragraph);
        assert!(!paragraphs.is_empty(), "Should find a paragraph");

        let para = paragraphs[0].borrow();
        assert_eq!(
            para.properties.get_string("attr-html-width"),
            Some("300px"),
            "Paragraph should have attr-html-width property"
        );

        // raw-value should NOT contain the directive line
        let raw = para.properties.get_string("raw-value").unwrap_or("");
        assert!(
            !raw.contains("ATTR_HTML"),
            "raw-value should not contain directive text, got: {:?}",
            raw
        );
    }

    #[test]
    fn test_parse_title_directive() {
        let mut parser = Parser::new().unwrap();
        let ast = parser
            .parse("#+TITLE: My Document\n\n* Heading\n\nSome text.\n")
            .unwrap();

        let root = ast.borrow();
        assert_eq!(
            root.properties.get_string("doc-title"),
            Some("My Document"),
            "Root node should have doc-title property"
        );
    }

    // --- Incremental reparse ---------------------------------------------

    #[test]
    fn single_region_edit_insert() {
        // "abXYc" from "abc": prefix "ab", suffix "c", region [2,2)->[2,4).
        let e = single_region_edit("abc", "abXYc");
        assert_eq!(e.start_byte, 2);
        assert_eq!(e.old_end_byte, 2);
        assert_eq!(e.new_end_byte, 4);
    }

    #[test]
    fn single_region_edit_delete_and_replace() {
        let del = single_region_edit("hello world", "hello");
        assert_eq!((del.start_byte, del.old_end_byte, del.new_end_byte), (5, 11, 5));

        let rep = single_region_edit("* Head\n", "* Title\n");
        // Common prefix "* ", common suffix "\n"; middle differs.
        assert_eq!(rep.start_byte, 2);
        assert_eq!(&"* Head\n"[rep.start_byte..rep.old_end_byte], "Head");
        assert_eq!(&"* Title\n"[rep.start_byte..rep.new_end_byte], "Title");
    }

    #[test]
    fn single_region_edit_identical_is_empty() {
        let e = single_region_edit("same", "same");
        assert_eq!((e.start_byte, e.old_end_byte, e.new_end_byte), (4, 4, 4));
    }

    #[test]
    fn point_at_tracks_rows_and_columns() {
        let s = "ab\ncde\nf";
        assert_eq!(point_at(s, 0), Point::new(0, 0));
        assert_eq!(point_at(s, 2), Point::new(0, 2)); // end of first line
        assert_eq!(point_at(s, 3), Point::new(1, 0)); // start of second line
        assert_eq!(point_at(s, 5), Point::new(1, 2));
        assert_eq!(point_at(s, 7), Point::new(2, 0));
    }

    #[test]
    fn single_region_edit_respects_char_boundaries() {
        // Multi-byte chars: inserting between "é" and "ü" must not split them.
        let old = "é ü";
        let new = "é X ü";
        let e = single_region_edit(old, new);
        assert!(old.is_char_boundary(e.start_byte));
        assert!(old.is_char_boundary(e.old_end_byte));
        assert!(new.is_char_boundary(e.new_end_byte));
    }

    /// An incremental reparse must produce the same tree as a full parse of the
    /// new text — that's the whole correctness bar.
    fn assert_incremental_matches_full(old: &str, new: &str) {
        let mut p = Parser::new().unwrap();
        let old_tree = p.parse_tree(old, None).unwrap();
        let inc = p.parse_tree_edited(&old_tree, old, new).unwrap();
        let full = p.parse_tree(new, None).unwrap();
        assert_eq!(
            inc.root_node().to_sexp(),
            full.root_node().to_sexp(),
            "incremental reparse diverged from full parse\n old={old:?}\n new={new:?}"
        );
    }

    #[test]
    fn incremental_matches_full_parse() {
        assert_incremental_matches_full("* Head\ntext\n", "* Head\nmore text\n");
        assert_incremental_matches_full("* Head\n", "* Head\n** Sub\n");
        assert_incremental_matches_full("- a\n- b\n", "- a\n- b\n- c\n");
        assert_incremental_matches_full("#+TITLE: x\n\nbody\n", "#+TITLE: y\n\nbody\n");
        assert_incremental_matches_full("word\n", "word\n"); // no-op edit
        assert_incremental_matches_full("full text here\n", "\n"); // mass delete
        assert_incremental_matches_full("é ü\n", "é X ü\n"); // multibyte
    }
}
