// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! CDP Accessibility Tree Pruner, Multi-Frame Stitcher, Epoch-Stamped Ref Table,
//! and Compact Snapshot Differ.
//!
//! Converts verbose Chromium `Accessibility.getFullAXTree` JSON payloads into an
//! ultra-compact YAML-like semantic representation (typically 85–95%+ byte/token
//! reduction) with monotonic interactive references (`[ref=e1]`, `[ref=e2]`, ...).

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;
use yq_redact::redact_secrets;

/// Errors raised during AX tree parsing or epoch-checked ref resolution.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum AxError {
    #[error(
        "stale snapshot epoch: caller passed epoch={expected}, but current page snapshot is epoch={current}; call snapshot() again before acting"
    )]
    StaleEpoch { expected: u64, current: u64 },

    #[error(
        "unknown element reference '{ref_id}' in snapshot epoch={epoch}; call snapshot() to refresh available refs"
    )]
    UnknownRef { ref_id: String, epoch: u64 },

    #[error("failed to parse Accessibility.getFullAXTree payload: {0}")]
    ParseError(String),
}

/// Element bounding box in CSS viewport coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct BoundingBox {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl BoundingBox {
    /// Returns the center `(x, y)` of this bounding box.
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

/// Raw CDP `AXValue` object inside an `AXNode`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AxValue {
    #[serde(rename = "type", default)]
    pub value_type: Option<String>,
    #[serde(default)]
    pub value: Option<Value>,
}

impl AxValue {
    /// Extracts a trimmed string representation if present.
    pub fn as_str_value(&self) -> Option<String> {
        match self.value.as_ref()? {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            Value::Bool(b) => Some(b.to_string()),
            _ => None,
        }
    }

    /// Extracts a boolean if present.
    pub fn as_bool_value(&self) -> Option<bool> {
        match self.value.as_ref()? {
            Value::Bool(b) => Some(*b),
            Value::String(s) => match s.to_ascii_lowercase().as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        }
    }
}

/// Raw CDP `AXProperty` entry inside an `AXNode`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AxProperty {
    pub name: String,
    #[serde(default)]
    pub value: AxValue,
}

/// Raw CDP `AXNode` returned by `Accessibility.getFullAXTree`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AxNode {
    #[serde(rename = "nodeId")]
    pub node_id: String,
    #[serde(default)]
    pub ignored: bool,
    #[serde(rename = "ignoredReasons", default)]
    pub ignored_reasons: Vec<AxProperty>,
    #[serde(default)]
    pub role: Option<AxValue>,
    #[serde(default)]
    pub name: Option<AxValue>,
    #[serde(default)]
    pub description: Option<AxValue>,
    #[serde(default)]
    pub value: Option<AxValue>,
    #[serde(default)]
    pub properties: Vec<AxProperty>,
    #[serde(rename = "childIds", default)]
    pub child_ids: Vec<String>,
    #[serde(rename = "parentId", default)]
    pub parent_id: Option<String>,
    #[serde(rename = "backendDOMNodeId", default)]
    pub backend_dom_node_id: Option<i64>,
    #[serde(rename = "frameId", default)]
    pub frame_id: Option<String>,
}

/// Raw CDP `Accessibility.getFullAXTree` response envelope.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FullAxTreeResponse {
    #[serde(default)]
    pub nodes: Vec<AxNode>,
}

/// One frame's accessibility tree ready for multi-frame stitching.
#[derive(Debug, Clone)]
pub struct FrameAxTree {
    /// CDP flattened `sessionId` owning this frame (`None` for the top-level page session).
    pub session_id: Option<String>,
    /// CDP `frameId` of this frame.
    pub frame_id: String,
    /// Optional `backendDOMNodeId` of the host `<iframe>` element in the parent frame.
    pub parent_iframe_backend_dom_node_id: Option<i64>,
    /// Raw AX nodes returned by `Accessibility.getFullAXTree`.
    pub nodes: Vec<AxNode>,
}

/// Resolved interactive element stored inside an epoch-stamped [`RefTable`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ElementRef {
    pub ref_id: String,
    pub session_id: Option<String>,
    pub frame_id: Option<String>,
    pub backend_dom_node_id: Option<i64>,
    pub role: String,
    pub name: String,
    pub value: Option<String>,
    pub is_password: bool,
    pub bbox: Option<BoundingBox>,
    pub url: Option<String>,
    pub checked: Option<String>,
    pub disabled: bool,
    pub focused: bool,
}

/// Epoch-stamped interactive reference table returned alongside every snapshot.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RefTable {
    pub epoch: u64,
    pub captured_at: DateTime<Utc>,
    pub page_url: Option<String>,
    pub page_title: Option<String>,
    pub refs: HashMap<String, ElementRef>,
    pub ordered_ref_ids: Vec<String>,
}

impl RefTable {
    /// Creates an empty reference table stamped with `epoch`.
    pub fn new(epoch: u64, page_url: Option<String>, page_title: Option<String>) -> Self {
        Self {
            epoch,
            captured_at: Utc::now(),
            page_url,
            page_title,
            refs: HashMap::new(),
            ordered_ref_ids: Vec::new(),
        }
    }

    /// Inserts an [`ElementRef`] into the table preserving insertion order.
    pub fn insert(&mut self, elem: ElementRef) {
        let id = elem.ref_id.clone();
        if !self.refs.contains_key(&id) {
            self.ordered_ref_ids.push(id.clone());
        }
        self.refs.insert(id, elem);
    }

    /// Resolves `ref_id` strictly validating that `expected_epoch == self.epoch`.
    pub fn resolve(&self, ref_id: &str, expected_epoch: u64) -> Result<&ElementRef, AxError> {
        if expected_epoch != self.epoch {
            return Err(AxError::StaleEpoch {
                expected: expected_epoch,
                current: self.epoch,
            });
        }
        let normalized = ref_id.trim().trim_start_matches("ref=");
        self.refs
            .get(normalized)
            .ok_or_else(|| AxError::UnknownRef {
                ref_id: ref_id.to_string(),
                epoch: self.epoch,
            })
    }

    /// Looks up a reference without epoch validation (diagnostic use only).
    pub fn get(&self, ref_id: &str) -> Option<&ElementRef> {
        let normalized = ref_id.trim().trim_start_matches("ref=");
        self.refs.get(normalized)
    }

    /// Number of interactive references in this snapshot.
    pub fn len(&self) -> usize {
        self.refs.len()
    }

    /// Returns `true` when this snapshot contains zero interactive references.
    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
    }
}

/// Compression and pruning statistics computed while building a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SnapshotStats {
    pub raw_node_count: usize,
    pub kept_node_count: usize,
    pub interactive_ref_count: usize,
    pub stitched_frame_count: usize,
    pub raw_bytes: usize,
    pub compact_bytes: usize,
    pub compression_ratio: f64,
}

/// Output of pruning and serializing a full (possibly multi-frame) AX tree.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotBuildResult {
    pub epoch: u64,
    pub yaml: String,
    pub ref_table: RefTable,
    pub stats: SnapshotStats,
}

/// Change classification for an interactive ref between two consecutive snapshots.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RefChange {
    Added {
        ref_id: String,
        role: String,
        name: String,
    },
    Removed {
        ref_id: String,
        role: String,
        name: String,
    },
    Modified {
        ref_id: String,
        role: String,
        name: String,
        prev_value: Option<String>,
        new_value: Option<String>,
    },
}

/// Compact diff between snapshot epoch `N-1` and epoch `N`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotDiff {
    pub from_epoch: u64,
    pub to_epoch: u64,
    pub added_lines: Vec<String>,
    pub removed_lines: Vec<String>,
    pub ref_changes: Vec<RefChange>,
    pub unchanged_line_count: usize,
}

impl SnapshotDiff {
    /// Returns `true` when there are no structural or value differences.
    pub fn is_empty(&self) -> bool {
        self.added_lines.is_empty() && self.removed_lines.is_empty() && self.ref_changes.is_empty()
    }

    /// Formats a token-efficient diff string for multi-step LLM context reuse.
    pub fn render_compact(&self) -> String {
        if self.is_empty() {
            return format!(
                "# snapshot_diff epoch={}->{} (no changes, unchanged={})\n",
                self.from_epoch, self.to_epoch, self.unchanged_line_count
            );
        }
        let mut out = format!(
            "# snapshot_diff epoch={}->{} (+{} -{} ~{} unchanged={})\n",
            self.from_epoch,
            self.to_epoch,
            self.added_lines.len(),
            self.removed_lines.len(),
            self.ref_changes.len(),
            self.unchanged_line_count
        );
        for line in &self.added_lines {
            out.push_str("+ ");
            out.push_str(line);
            out.push('\n');
        }
        for line in &self.removed_lines {
            out.push_str("- ");
            out.push_str(line);
            out.push('\n');
        }
        for change in &self.ref_changes {
            if let RefChange::Modified {
                ref_id,
                role,
                name,
                prev_value,
                new_value,
            } = change
            {
                let old_v = prev_value.as_deref().unwrap_or("");
                let new_v = new_value.as_deref().unwrap_or("");
                out.push_str(&format!(
                    "~ [ref={ref_id}] {role} \"{}\": \"{}\" -> \"{}\"\n",
                    escape_yaml_str(name),
                    escape_yaml_str(old_v),
                    escape_yaml_str(new_v)
                ));
            }
        }
        out
    }
}

/// Parses a single `Accessibility.getFullAXTree` JSON response into a pruned snapshot.
pub fn parse_and_build_snapshot(
    raw_ax_json: &Value,
    epoch: u64,
    page_url: Option<String>,
    page_title: Option<String>,
) -> Result<SnapshotBuildResult, AxError> {
    let raw_bytes = serde_json::to_vec(raw_ax_json)
        .map_err(|e| AxError::ParseError(e.to_string()))?
        .len();
    let parsed: FullAxTreeResponse = serde_json::from_value(raw_ax_json.clone())
        .map_err(|e| AxError::ParseError(e.to_string()))?;
    let main_frame = FrameAxTree {
        session_id: None,
        frame_id: "main".to_string(),
        parent_iframe_backend_dom_node_id: None,
        nodes: parsed.nodes,
    };
    Ok(build_snapshot_from_frames(
        &main_frame,
        &[],
        epoch,
        page_url,
        page_title,
        Some(raw_bytes),
    ))
}

/// Builds a pruned, stitched semantic snapshot from a top-level frame and zero or more child iframes.
pub fn build_snapshot_from_frames(
    main_frame: &FrameAxTree,
    child_frames: &[FrameAxTree],
    epoch: u64,
    page_url: Option<String>,
    page_title: Option<String>,
    raw_bytes_override: Option<usize>,
) -> SnapshotBuildResult {
    let raw_node_count =
        main_frame.nodes.len() + child_frames.iter().map(|f| f.nodes.len()).sum::<usize>();
    let raw_bytes = raw_bytes_override.unwrap_or_else(|| {
        let mut total = serde_json::to_vec(&main_frame.nodes)
            .map(|v| v.len())
            .unwrap_or(0);
        for child in child_frames {
            total += serde_json::to_vec(&child.nodes)
                .map(|v| v.len())
                .unwrap_or(0);
        }
        total
    });

    let inferred_title = page_title.or_else(|| find_root_title(&main_frame.nodes));
    let mut ref_table = RefTable::new(epoch, page_url.clone(), inferred_title.clone());
    let mut ref_counter = 0usize;
    let mut stitched_indices: HashSet<usize> = HashSet::new();

    let mut children_by_backend_id: HashMap<i64, Vec<usize>> = HashMap::new();
    for (idx, frame) in child_frames.iter().enumerate() {
        if let Some(backend_id) = frame.parent_iframe_backend_dom_node_id {
            children_by_backend_id
                .entry(backend_id)
                .or_default()
                .push(idx);
        }
    }

    let mut ctx = PruneContext {
        child_frames,
        children_by_backend_id: &children_by_backend_id,
        stitched_indices: &mut stitched_indices,
        ref_table: &mut ref_table,
        ref_counter: &mut ref_counter,
        kept_nodes: 0,
    };

    let mut root_items = prune_frame(main_frame, &mut ctx, 0);

    // Append any child frames whose host <iframe> backendDOMNodeId did not appear in main_frame.
    for (idx, frame) in child_frames.iter().enumerate() {
        if !ctx.stitched_indices.contains(&idx) {
            ctx.stitched_indices.insert(idx);
            let nested = prune_frame(frame, &mut ctx, 0);
            if !nested.is_empty() {
                ctx.kept_nodes += 1;
                root_items.push(PrunedNode {
                    role: "iframe".to_string(),
                    name: frame.frame_id.clone(),
                    ref_id: None,
                    attrs: Vec::new(),
                    children: nested,
                });
            }
        }
    }

    let kept_node_count = ctx.kept_nodes;
    let stitched_frame_count = 1 + ctx.stitched_indices.len();

    let mut yaml = String::new();
    yaml.push_str(&format!("# snapshot epoch={epoch}"));
    if let Some(url) = page_url.as_deref() {
        yaml.push_str(&format!(
            " url=\"{}\"",
            escape_yaml_str(&redact_secrets(url))
        ));
    }
    if let Some(title) = inferred_title.as_deref().filter(|t| !t.is_empty()) {
        yaml.push_str(&format!(" title=\"{}\"", escape_yaml_str(title)));
    }
    yaml.push('\n');

    for item in &root_items {
        render_pruned_node(item, 0, &mut yaml);
    }

    let compact_bytes = yaml.len();
    let compression_ratio = if raw_bytes == 0 {
        0.0
    } else {
        (1.0 - (compact_bytes as f64 / raw_bytes as f64)).clamp(0.0, 1.0)
    };

    let stats = SnapshotStats {
        raw_node_count,
        kept_node_count,
        interactive_ref_count: ref_table.len(),
        stitched_frame_count,
        raw_bytes,
        compact_bytes,
        compression_ratio,
    };

    SnapshotBuildResult {
        epoch,
        yaml,
        ref_table,
        stats,
    }
}

/// Computes a compact semantic diff between two snapshots.
pub fn diff_snapshots(prev: &SnapshotBuildResult, next: &SnapshotBuildResult) -> SnapshotDiff {
    let prev_lines: Vec<&str> = prev
        .yaml
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();
    let next_lines: Vec<&str> = next
        .yaml
        .lines()
        .filter(|l| !l.starts_with('#') && !l.trim().is_empty())
        .collect();

    let prev_set: HashSet<&str> = prev_lines.iter().copied().collect();
    let next_set: HashSet<&str> = next_lines.iter().copied().collect();

    let mut added_lines = Vec::new();
    let mut unchanged_line_count = 0usize;
    for line in &next_lines {
        if prev_set.contains(line) {
            unchanged_line_count += 1;
        } else {
            added_lines.push((*line).to_string());
        }
    }

    let mut removed_lines = Vec::new();
    for line in &prev_lines {
        if !next_set.contains(line) {
            removed_lines.push((*line).to_string());
        }
    }

    // Track ref value/state changes by stable key `(session_id, backend_dom_node_id, role, name)`.
    let mut prev_by_key: HashMap<RefStableKey, &ElementRef> = HashMap::new();
    for elem in prev.ref_table.refs.values() {
        prev_by_key.insert(RefStableKey::from_elem(elem), elem);
    }

    let mut next_by_key: HashMap<RefStableKey, &ElementRef> = HashMap::new();
    for elem in next.ref_table.refs.values() {
        next_by_key.insert(RefStableKey::from_elem(elem), elem);
    }

    let mut ref_changes = Vec::new();
    for id in &next.ref_table.ordered_ref_ids {
        if let Some(curr) = next.ref_table.refs.get(id) {
            let key = RefStableKey::from_elem(curr);
            match prev_by_key.get(&key) {
                None => ref_changes.push(RefChange::Added {
                    ref_id: curr.ref_id.clone(),
                    role: curr.role.clone(),
                    name: curr.name.clone(),
                }),
                Some(old) if old.value != curr.value || old.checked != curr.checked => {
                    ref_changes.push(RefChange::Modified {
                        ref_id: curr.ref_id.clone(),
                        role: curr.role.clone(),
                        name: curr.name.clone(),
                        prev_value: old.value.clone(),
                        new_value: curr.value.clone(),
                    });
                }
                Some(_) => {}
            }
        }
    }

    for id in &prev.ref_table.ordered_ref_ids {
        if let Some(old) = prev.ref_table.refs.get(id) {
            let key = RefStableKey::from_elem(old);
            if !next_by_key.contains_key(&key) {
                ref_changes.push(RefChange::Removed {
                    ref_id: old.ref_id.clone(),
                    role: old.role.clone(),
                    name: old.name.clone(),
                });
            }
        }
    }

    SnapshotDiff {
        from_epoch: prev.epoch,
        to_epoch: next.epoch,
        added_lines,
        removed_lines,
        ref_changes,
        unchanged_line_count,
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RefStableKey {
    session_id: Option<String>,
    backend_dom_node_id: Option<i64>,
    role: String,
    name: String,
}

impl RefStableKey {
    fn from_elem(elem: &ElementRef) -> Self {
        Self {
            session_id: elem.session_id.clone(),
            backend_dom_node_id: elem.backend_dom_node_id,
            role: elem.role.clone(),
            name: elem.name.clone(),
        }
    }
}

struct PruneContext<'a> {
    child_frames: &'a [FrameAxTree],
    children_by_backend_id: &'a HashMap<i64, Vec<usize>>,
    stitched_indices: &'a mut HashSet<usize>,
    ref_table: &'a mut RefTable,
    ref_counter: &'a mut usize,
    kept_nodes: usize,
}

#[derive(Debug, Clone)]
struct PrunedNode {
    role: String,
    name: String,
    ref_id: Option<String>,
    attrs: Vec<String>,
    children: Vec<PrunedNode>,
}

const MAX_TREE_DEPTH: usize = 64;

fn prune_frame(frame: &FrameAxTree, ctx: &mut PruneContext<'_>, depth: usize) -> Vec<PrunedNode> {
    if frame.nodes.is_empty() || depth >= MAX_TREE_DEPTH {
        return Vec::new();
    }

    let node_map: HashMap<&str, &AxNode> = frame
        .nodes
        .iter()
        .map(|n| (n.node_id.as_str(), n))
        .collect();

    let mut has_parent: HashSet<&str> = HashSet::new();
    for node in &frame.nodes {
        for cid in &node.child_ids {
            has_parent.insert(cid.as_str());
        }
    }

    let roots: Vec<&AxNode> = frame
        .nodes
        .iter()
        .filter(|n| !has_parent.contains(n.node_id.as_str()))
        .collect();

    let mut visited: HashSet<&str> = HashSet::new();
    let mut out = Vec::new();
    let roots_to_walk: Vec<&AxNode> = if roots.is_empty() {
        vec![&frame.nodes[0]]
    } else {
        roots
    };

    for root in roots_to_walk {
        out.extend(prune_node(
            root,
            &node_map,
            frame,
            ctx,
            &mut visited,
            None,
            depth,
        ));
    }
    out
}

fn prune_node<'a>(
    node: &'a AxNode,
    node_map: &HashMap<&'a str, &'a AxNode>,
    frame: &FrameAxTree,
    ctx: &mut PruneContext<'_>,
    visited: &mut HashSet<&'a str>,
    parent_name: Option<&str>,
    depth: usize,
) -> Vec<PrunedNode> {
    if depth >= MAX_TREE_DEPTH || !visited.insert(node.node_id.as_str()) {
        return Vec::new();
    }

    // If explicitly hidden/inert, prune the whole subtree.
    if node.ignored && is_hidden_subtree(node) {
        return Vec::new();
    }

    let raw_role = node
        .role
        .as_ref()
        .and_then(AxValue::as_str_value)
        .unwrap_or_default();
    let role_norm = normalize_role(&raw_role);
    let name = node
        .name
        .as_ref()
        .and_then(AxValue::as_str_value)
        .map(|s| normalize_whitespace(&s))
        .unwrap_or_default();

    let child_parent_name = if name.is_empty() {
        parent_name
    } else {
        Some(name.as_str())
    };

    let mut kept_children = Vec::new();
    for cid in &node.child_ids {
        if let Some(child) = node_map.get(cid.as_str()) {
            kept_children.extend(prune_node(
                child,
                node_map,
                frame,
                ctx,
                visited,
                child_parent_name,
                depth + 1,
            ));
        }
    }

    // Stitch any matching child iframe tree directly beneath this iframe host node.
    if let Some(frame_indices) = node
        .backend_dom_node_id
        .and_then(|backend_id| ctx.children_by_backend_id.get(&backend_id))
    {
        for &idx in frame_indices {
            if ctx.stitched_indices.insert(idx) {
                let child_frame = &ctx.child_frames[idx];
                kept_children.extend(prune_frame(child_frame, ctx, depth + 1));
            }
        }
    }

    // Ignored wrapper nodes are dropped; their non-ignored kept children are lifted up.
    if node.ignored {
        return kept_children;
    }

    // RootWebArea / WebArea / document wrappers lift children directly to keep YAML flat.
    if matches!(role_norm.as_str(), "rootwebarea" | "webarea" | "document") {
        return kept_children;
    }

    // Purely structural wrappers (`none`, `generic`, `inlinetextbox`, `linebreak`, etc.) are lifted.
    if is_structural_wrapper(&role_norm) {
        return kept_children;
    }

    // Deduplicate StaticText when it merely repeats the parent element's accessible name.
    if role_norm == "text" {
        if name.is_empty() || parent_name.is_some_and(|p| p == name) {
            return kept_children;
        }
        ctx.kept_nodes += 1;
        return vec![PrunedNode {
            role: "text".to_string(),
            name,
            ref_id: None,
            attrs: Vec::new(),
            children: kept_children,
        }];
    }

    let interactive = is_interactive_role(&role_norm);
    let landmark = is_landmark_or_semantic_role(&role_norm);

    if !interactive && !landmark {
        if name.is_empty() {
            return kept_children;
        }
        // Keep named non-wrapper elements (e.g. `img` with alt text).
        ctx.kept_nodes += 1;
        return vec![PrunedNode {
            role: role_norm,
            name,
            ref_id: None,
            attrs: Vec::new(),
            children: kept_children,
        }];
    }

    // Drop completely empty landmarks with no name and no kept children.
    if !interactive && name.is_empty() && kept_children.is_empty() {
        return Vec::new();
    }

    let is_password = detect_password_node(node, &role_norm, &name);
    let raw_value = node
        .value
        .as_ref()
        .and_then(AxValue::as_str_value)
        .map(|s| normalize_whitespace(&s))
        .filter(|s| !s.is_empty());
    let safe_value = raw_value.map(|v| {
        if is_password {
            "[PASSWORD_REDACTED]".to_string()
        } else {
            redact_secrets(&v)
        }
    });

    let url = find_property_str(node, "url");
    let checked = find_property_str(node, "checked");
    let level = find_property_str(node, "level");
    let disabled = find_property_bool(node, "disabled").unwrap_or(false);
    let focused = find_property_bool(node, "focused").unwrap_or(false);

    let mut attrs = Vec::new();
    if let Some(lvl) = level {
        attrs.push(format!("level={lvl}"));
    }
    if let Some(ref val) = safe_value {
        attrs.push(format!("value=\"{}\"", escape_yaml_str(val)));
    }
    if let Some(ref chk) = checked {
        attrs.push(format!("checked={chk}"));
    }
    if disabled {
        attrs.push("disabled".to_string());
    }
    if focused {
        attrs.push("focused".to_string());
    }
    if is_password {
        attrs.push("sensitive=password".to_string());
    }

    let ref_id = if interactive {
        *ctx.ref_counter += 1;
        let id = format!("e{}", *ctx.ref_counter);
        let elem = ElementRef {
            ref_id: id.clone(),
            session_id: frame.session_id.clone(),
            frame_id: node
                .frame_id
                .clone()
                .or_else(|| Some(frame.frame_id.clone())),
            backend_dom_node_id: node.backend_dom_node_id,
            role: role_norm.clone(),
            name: name.clone(),
            value: safe_value,
            is_password,
            bbox: None,
            url,
            checked,
            disabled,
            focused,
        };
        ctx.ref_table.insert(elem);
        Some(id)
    } else {
        None
    };

    ctx.kept_nodes += 1;
    vec![PrunedNode {
        role: role_norm,
        name,
        ref_id,
        attrs,
        children: kept_children,
    }]
}

fn render_pruned_node(node: &PrunedNode, indent: usize, out: &mut String) {
    for _ in 0..indent {
        out.push_str("  ");
    }
    out.push_str("- ");
    out.push_str(&node.role);
    if !node.name.is_empty() {
        out.push_str(" \"");
        out.push_str(&escape_yaml_str(&redact_secrets(&node.name)));
        out.push('"');
    }
    if let Some(ref_id) = node.ref_id.as_deref() {
        out.push_str(&format!(" [ref={ref_id}]"));
    }
    if !node.attrs.is_empty() {
        out.push(' ');
        out.push_str(&node.attrs.join(" "));
    }
    if !node.children.is_empty() {
        out.push(':');
    }
    out.push('\n');

    for child in &node.children {
        render_pruned_node(child, indent + 1, out);
    }
}

fn normalize_role(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "statictext" => "text".to_string(),
        "genericcontainer" | "generic" => "generic".to_string(),
        "none" | "presentation" | "ignored" => "none".to_string(),
        "textfield" | "textbox" => "textbox".to_string(),
        "pushbutton" | "button" => "button".to_string(),
        "hyperlink" | "link" => "link".to_string(),
        "iframepresentational" => "iframe".to_string(),
        other => other.to_string(),
    }
}

fn is_structural_wrapper(role: &str) -> bool {
    matches!(
        role,
        "" | "none"
            | "generic"
            | "inlinetextbox"
            | "linebreak"
            | "layouttable"
            | "layouttablerow"
            | "layouttablecell"
            | "paragraph"
            | "section"
            | "group"
            | "div"
            | "span"
            | "svgroot"
    )
}

fn is_interactive_role(role: &str) -> bool {
    matches!(
        role,
        "button"
            | "link"
            | "textbox"
            | "password"
            | "combobox"
            | "checkbox"
            | "radio"
            | "tab"
            | "menuitem"
            | "menuitemcheckbox"
            | "menuitemradio"
            | "slider"
            | "switch"
            | "searchbox"
            | "spinbutton"
            | "option"
            | "listbox"
            | "treeitem"
            | "textarea"
    )
}

fn is_landmark_or_semantic_role(role: &str) -> bool {
    matches!(
        role,
        "heading"
            | "navigation"
            | "main"
            | "dialog"
            | "alertdialog"
            | "alert"
            | "region"
            | "banner"
            | "complementary"
            | "contentinfo"
            | "form"
            | "article"
            | "list"
            | "listitem"
            | "table"
            | "row"
            | "cell"
            | "columnheader"
            | "rowheader"
            | "status"
            | "iframe"
            | "tablist"
            | "menu"
            | "menubar"
    )
}

fn is_hidden_subtree(node: &AxNode) -> bool {
    node.ignored_reasons.iter().any(|prop| {
        matches!(
            prop.name.to_ascii_lowercase().as_str(),
            "hidden"
                | "ariahidden"
                | "ariahiddenelement"
                | "ariahiddensubtree"
                | "inert"
                | "inertelement"
                | "inertsubtree"
                | "stylevisibility"
                | "notrendered"
        )
    })
}

fn detect_password_node(node: &AxNode, role_norm: &str, name: &str) -> bool {
    if role_norm == "password" {
        return true;
    }
    if find_property_str(node, "inputType").is_some_and(|t| t.eq_ignore_ascii_case("password")) {
        return true;
    }
    if find_property_bool(node, "isPassword").unwrap_or(false) {
        return true;
    }
    if matches!(role_norm, "textbox" | "searchbox" | "textarea") {
        let lower = name.to_lowercase();
        return lower.contains("password")
            || lower.contains("passwd")
            || lower.contains("passcode")
            || lower.contains("密码")
            || lower.contains("口令");
    }
    false
}

fn find_property_str(node: &AxNode, prop_name: &str) -> Option<String> {
    node.properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(prop_name))
        .and_then(|p| p.value.as_str_value())
        .filter(|s| !s.trim().is_empty())
}

fn find_property_bool(node: &AxNode, prop_name: &str) -> Option<bool> {
    node.properties
        .iter()
        .find(|p| p.name.eq_ignore_ascii_case(prop_name))
        .and_then(|p| p.value.as_bool_value())
}

fn find_root_title(nodes: &[AxNode]) -> Option<String> {
    for node in nodes {
        let role = node
            .role
            .as_ref()
            .and_then(AxValue::as_str_value)
            .unwrap_or_default();
        if !matches!(
            role.to_ascii_lowercase().as_str(),
            "rootwebarea" | "webarea" | "document"
        ) {
            continue;
        }
        if let Some(title) = node
            .name
            .as_ref()
            .and_then(AxValue::as_str_value)
            .map(|s| normalize_whitespace(&s))
            .filter(|s| !s.is_empty())
        {
            return Some(title);
        }
    }
    None
}

fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn escape_yaml_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace(['\n', '\r'], " ")
}
