//! Local knowledge graph combining explicit `[[id:...]]` references,
//! human-readable `[[Title]]` wikilinks, excerpt links, and shared tags.

use crate::store::{Document, SpaceId, Store, StoreError};
use jwm_file_core::Cancellation;
use jwm_markdown::references;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap},
    f64::consts::TAU,
    fs,
    path::{Path, PathBuf},
};

const MAX_GRAPH_NODES: usize = 1024;
const MAX_NOTE_READ_BYTES: u64 = 512 * 1024;
const LAYOUT_ITERATIONS: usize = 80;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, Ord, PartialOrd)]
pub enum EdgeKind {
    ExplicitLink,
    Wikilink,
    SharedTag,
}

#[derive(Clone, Debug)]
pub struct GraphNode {
    pub document_id: String,
    pub title: String,
    pub path: PathBuf,
    pub tags: Vec<String>,
    pub incoming: usize,
    pub outgoing: usize,
    pub cluster: usize,
    pub x: f64,
    pub y: f64,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GraphEdge {
    pub from: usize,
    pub to: usize,
    pub kind: EdgeKind,
    pub label: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct KnowledgeGraph {
    pub nodes: Vec<GraphNode>,
    pub edges: Vec<GraphEdge>,
    pub broken_links: Vec<(usize, String)>,
}

impl KnowledgeGraph {
    /// Count nodes that have neither incoming nor outgoing edges.
    pub fn orphan_count(&self) -> usize {
        self.nodes
            .iter()
            .filter(|n| n.incoming == 0 && n.outgoing == 0)
            .count()
    }

    /// Build a space-scoped knowledge graph from collected documents, reading
    /// each Markdown source once up to a bounded size to extract titles, tags,
    /// `[[id:...]]`, excerpt links, and `[[Title]]` wikilinks.
    pub fn build(store: &Store, space: SpaceId, cancel: &Cancellation) -> Result<Self, StoreError> {
        let docs = store.documents(space, None)?;
        let cap = docs.len().min(MAX_GRAPH_NODES);
        let mut nodes = Vec::with_capacity(cap);
        let mut cached_texts: Vec<Option<String>> = Vec::with_capacity(cap);
        let mut id_to_index = HashMap::<String, usize>::new();
        let mut title_lookup = HashMap::<String, Vec<usize>>::new();
        let mut stem_lookup = HashMap::<String, Vec<usize>>::new();
        let mut excerpt_to_doc = HashMap::<String, usize>::new();

        for doc in docs.into_iter().take(MAX_GRAPH_NODES) {
            if cancel.check().is_err() {
                return Ok(Self::default());
            }
            let idx = nodes.len();
            let text = is_markdown_path(&doc.path)
                .then(|| read_bounded_utf8(&doc.path))
                .flatten();
            let title = derive_title_from_text(&doc, text.as_deref());
            let mut tags = store.document_tags(space, &doc.id).unwrap_or_default();
            if let Some(body) = text.as_deref() {
                for tag in jwm_markdown::metadata::tags(body) {
                    if !tags
                        .iter()
                        .any(|existing| existing.eq_ignore_ascii_case(&tag))
                    {
                        tags.push(tag);
                    }
                }
            }
            id_to_index.insert(doc.id.clone(), idx);
            title_lookup
                .entry(normalize_key(&title))
                .or_default()
                .push(idx);
            if let Some(stem) = doc.path.file_stem().and_then(|s| s.to_str()) {
                stem_lookup
                    .entry(normalize_key(stem))
                    .or_default()
                    .push(idx);
            }
            if let Ok(excerpts) = store.excerpts(space, &doc.id) {
                for excerpt in excerpts {
                    excerpt_to_doc.insert(excerpt.id, idx);
                }
            }
            if let Ok(pdf_excerpts) = store.pdf_excerpts(space, &doc.id) {
                for excerpt in pdf_excerpts {
                    excerpt_to_doc.insert(excerpt.id, idx);
                }
            }
            cached_texts.push(text);
            nodes.push(GraphNode {
                document_id: doc.id,
                title,
                path: doc.path,
                tags,
                incoming: 0,
                outgoing: 0,
                cluster: 0,
                x: 0.0,
                y: 0.0,
            });
        }

        let mut direct_edges = BTreeSet::<(usize, usize, EdgeKind)>::new();
        let mut edge_labels = HashMap::<(usize, usize, EdgeKind), Option<String>>::new();
        let mut tag_groups = BTreeMap::<String, Vec<usize>>::new();
        let mut broken_links = Vec::<(usize, String)>::new();

        for (from, node) in nodes.iter().enumerate() {
            if cancel.check().is_err() {
                return Ok(Self::default());
            }
            for tag in &node.tags {
                tag_groups.entry(normalize_key(tag)).or_default().push(from);
            }
            let Some(text) = cached_texts[from].as_deref() else {
                continue;
            };
            // 1. Explicit `[[id:...]]` note references and excerpt citations.
            for link in references::links(text) {
                let target = match link.kind {
                    references::Kind::Note => id_to_index.get(link.id).copied(),
                    references::Kind::Excerpt => excerpt_to_doc.get(link.id).copied(),
                };
                if let Some(to) = target
                    && to != from
                {
                    let key = (from, to, EdgeKind::ExplicitLink);
                    direct_edges.insert(key);
                    edge_labels.entry(key).or_insert(None);
                }
            }
            // 2. Human-readable `[[Note Title]]` / `[[Note Title|Alias]]` wikilinks.
            for wiki in extract_title_wikilinks(text) {
                let norm = normalize_key(&wiki.target);
                let resolved = title_lookup
                    .get(&norm)
                    .or_else(|| stem_lookup.get(&norm))
                    .filter(|candidates| candidates.len() == 1)
                    .map(|candidates| candidates[0]);
                if let Some(to) = resolved {
                    if to != from && !direct_edges.contains(&(from, to, EdgeKind::ExplicitLink)) {
                        let key = (from, to, EdgeKind::Wikilink);
                        direct_edges.insert(key);
                        edge_labels.entry(key).or_insert_with(|| wiki.alias.clone());
                    }
                } else if broken_links.len() < 256 {
                    broken_links.push((from, wiki.target));
                }
            }
        }

        // 3. Shared-tag secondary edges (bounded per tag so hub tags don't flood the graph).
        let mut edges = Vec::new();
        for (from, to, kind) in &direct_edges {
            edges.push(GraphEdge {
                from: *from,
                to: *to,
                kind: *kind,
                label: edge_labels.get(&(*from, *to, *kind)).cloned().flatten(),
            });
        }
        let mut tag_pairs = BTreeSet::<(usize, usize)>::new();
        for (tag, mut members) in tag_groups {
            members.sort_unstable();
            members.dedup();
            if members.len() < 2 || members.len() > 24 {
                continue;
            }
            for i in 0..members.len() {
                for j in (i + 1)..members.len() {
                    let (a, b) = (members[i], members[j]);
                    if direct_edges.contains(&(a, b, EdgeKind::ExplicitLink))
                        || direct_edges.contains(&(b, a, EdgeKind::ExplicitLink))
                        || direct_edges.contains(&(a, b, EdgeKind::Wikilink))
                        || direct_edges.contains(&(b, a, EdgeKind::Wikilink))
                    {
                        continue;
                    }
                    if tag_pairs.insert((a, b)) {
                        edges.push(GraphEdge {
                            from: a,
                            to: b,
                            kind: EdgeKind::SharedTag,
                            label: Some(format!("#{tag}")),
                        });
                    }
                }
            }
        }

        for edge in &edges {
            nodes[edge.from].outgoing += 1;
            nodes[edge.to].incoming += 1;
        }

        let mut graph = Self {
            nodes,
            edges,
            broken_links,
        };
        graph.assign_clusters();
        graph.compute_layout();
        Ok(graph)
    }

    fn assign_clusters(&mut self) {
        let n = self.nodes.len();
        if n == 0 {
            return;
        }
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); n];
        for edge in &self.edges {
            adj[edge.from].push(edge.to);
            adj[edge.to].push(edge.from);
        }
        let mut visited = vec![false; n];
        let mut cluster_id = 0usize;
        let mut stack = Vec::new();
        for start in 0..n {
            if visited[start] {
                continue;
            }
            visited[start] = true;
            if adj[start].is_empty() {
                self.nodes[start].cluster = 0;
                continue;
            }
            cluster_id += 1;
            stack.push(start);
            while let Some(u) = stack.pop() {
                self.nodes[u].cluster = cluster_id;
                for &v in &adj[u] {
                    if !visited[v] {
                        visited[v] = true;
                        stack.push(v);
                    }
                }
            }
        }
    }

    /// Extract the 1-hop neighborhood subgraph around a specific document ID.
    pub fn local_neighborhood(&self, center_document_id: &str) -> Self {
        let Some(center) = self
            .nodes
            .iter()
            .position(|node| node.document_id == center_document_id)
        else {
            return Self::default();
        };
        let mut keep = BTreeSet::new();
        keep.insert(center);
        for edge in &self.edges {
            if edge.from == center {
                keep.insert(edge.to);
            } else if edge.to == center {
                keep.insert(edge.from);
            }
        }
        let mut remap = HashMap::new();
        let mut nodes = Vec::with_capacity(keep.len());
        for old_idx in keep {
            remap.insert(old_idx, nodes.len());
            let mut node = self.nodes[old_idx].clone();
            node.incoming = 0;
            node.outgoing = 0;
            nodes.push(node);
        }
        let mut edges = Vec::new();
        for edge in &self.edges {
            if let (Some(&from), Some(&to)) = (remap.get(&edge.from), remap.get(&edge.to)) {
                nodes[from].outgoing += 1;
                nodes[to].incoming += 1;
                edges.push(GraphEdge {
                    from,
                    to,
                    kind: edge.kind,
                    label: edge.label.clone(),
                });
            }
        }
        let mut sub = Self {
            nodes,
            edges,
            broken_links: Vec::new(),
        };
        sub.assign_clusters();
        sub.compute_layout();
        if let Some(&new_center) = remap.get(&center) {
            // Pin the center node cleanly at the origin for local-graph readability.
            let dx = sub.nodes[new_center].x;
            let dy = sub.nodes[new_center].y;
            for node in &mut sub.nodes {
                node.x -= dx;
                node.y -= dy;
            }
            sub.normalize_coords();
        }
        sub
    }

    fn compute_layout(&mut self) {
        let n = self.nodes.len();
        if n == 0 {
            return;
        }
        if n == 1 {
            self.nodes[0].x = 0.0;
            self.nodes[0].y = 0.0;
            return;
        }
        // Deterministic initial circle placement
        for (i, node) in self.nodes.iter_mut().enumerate() {
            let angle = TAU * (i as f64) / (n as f64);
            node.x = angle.cos() * 0.75;
            node.y = angle.sin() * 0.75;
        }
        let k = (2.4 / (n as f64).sqrt()).clamp(0.18, 0.75);
        let mut disp = vec![(0.0f64, 0.0f64); n];
        for iter in 0..LAYOUT_ITERATIONS {
            disp.fill((0.0, 0.0));
            // Repulsive forces between all pairs
            for i in 0..n {
                for j in (i + 1)..n {
                    let dx = self.nodes[i].x - self.nodes[j].x;
                    let dy = self.nodes[i].y - self.nodes[j].y;
                    let dist = (dx * dx + dy * dy).sqrt().max(0.01);
                    let force = (k * k) / dist;
                    let fx = (dx / dist) * force;
                    let fy = (dy / dist) * force;
                    disp[i].0 += fx;
                    disp[i].1 += fy;
                    disp[j].0 -= fx;
                    disp[j].1 -= fy;
                }
            }
            // Attractive forces along edges
            for edge in &self.edges {
                let dx = self.nodes[edge.from].x - self.nodes[edge.to].x;
                let dy = self.nodes[edge.from].y - self.nodes[edge.to].y;
                let dist = (dx * dx + dy * dy).sqrt().max(0.01);
                let weight = match edge.kind {
                    EdgeKind::ExplicitLink => 1.25,
                    EdgeKind::Wikilink => 1.0,
                    EdgeKind::SharedTag => 0.45,
                };
                let force = weight * (dist * dist) / k;
                let fx = (dx / dist) * force;
                let fy = (dy / dist) * force;
                disp[edge.from].0 -= fx;
                disp[edge.from].1 -= fy;
                disp[edge.to].0 += fx;
                disp[edge.to].1 += fy;
            }
            // Gentle gravity toward origin so disconnected clusters stay framed
            for (i, node) in self.nodes.iter().enumerate() {
                disp[i].0 -= node.x * 0.06;
                disp[i].1 -= node.y * 0.06;
            }
            let temp = 0.25 * (1.0 - (iter as f64) / (LAYOUT_ITERATIONS as f64));
            for (i, node) in self.nodes.iter_mut().enumerate() {
                let (dx, dy) = disp[i];
                let len = (dx * dx + dy * dy).sqrt().max(1e-6);
                let step = len.min(temp);
                node.x += (dx / len) * step;
                node.y += (dy / len) * step;
            }
        }
        self.normalize_coords();
    }

    fn normalize_coords(&mut self) {
        let max_abs = self
            .nodes
            .iter()
            .fold(0.0f64, |acc, n| acc.max(n.x.abs()).max(n.y.abs()));
        if max_abs > 1e-6 {
            let scale = 0.88 / max_abs;
            for node in &mut self.nodes {
                node.x *= scale;
                node.y *= scale;
            }
        }
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnlinkedMention {
    pub source_document_id: String,
    pub source_title: String,
    pub source_path: PathBuf,
    pub line: usize,
    pub snippet: String,
    pub range: std::ops::Range<usize>,
}

/// Find collected Markdown notes in `space` that mention `document_id`'s title
/// or filename stem in prose without already linking to it via `[[...]]`.
pub fn find_unlinked_mentions(
    store: &Store,
    space: SpaceId,
    document_id: &str,
    cancel: &Cancellation,
) -> Result<Vec<UnlinkedMention>, StoreError> {
    let docs = store.documents(space, None)?;
    let Some(target) = docs.iter().find(|d| d.id == document_id) else {
        return Ok(Vec::new());
    };
    let target_text = is_markdown_path(&target.path)
        .then(|| read_bounded_utf8(&target.path))
        .flatten();
    let title = derive_title_from_text(target, target_text.as_deref());
    let mut terms = Vec::new();
    let norm_title = title.trim().to_lowercase();
    if norm_title.chars().count() >= 3 {
        terms.push(norm_title);
    }
    if let Some(stem) = target.path.file_stem().and_then(|s| s.to_str()) {
        let norm_stem = stem.trim().to_lowercase();
        if norm_stem.chars().count() >= 3 && !terms.contains(&norm_stem) {
            terms.push(norm_stem);
        }
    }
    if terms.is_empty() {
        return Ok(Vec::new());
    }

    let mut mentions = Vec::new();
    for doc in docs.iter().take(MAX_GRAPH_NODES) {
        if cancel.check().is_err() || mentions.len() >= 64 {
            break;
        }
        if doc.id == document_id || !is_markdown_path(&doc.path) {
            continue;
        }
        let Some(text) = read_bounded_utf8(&doc.path) else {
            continue;
        };
        let linked_ranges: Vec<std::ops::Range<usize>> = extract_title_wikilinks_with_ranges(&text)
            .into_iter()
            .map(|l| l.range)
            .chain(references::links(&text).into_iter().map(|l| l.range))
            .collect();
        let lower = text.to_lowercase();
        let source_title = derive_title_from_text(doc, Some(&text));
        for term in &terms {
            if let Some(byte_pos) = find_unlinked_occurrence(&text, &lower, term, &linked_ranges) {
                let end = text.floor_char_boundary((byte_pos + term.len()).min(text.len()));
                let line = text.as_bytes()[..byte_pos]
                    .iter()
                    .filter(|&&b| b == b'\n')
                    .count()
                    + 1;
                let ctx_start = text.ceil_char_boundary(byte_pos.saturating_sub(48));
                let ctx_end = text.floor_char_boundary((end + 72).min(text.len()));
                let snippet = text[ctx_start..ctx_end]
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ");
                mentions.push(UnlinkedMention {
                    source_document_id: doc.id.clone(),
                    source_title,
                    source_path: doc.path.clone(),
                    line,
                    snippet,
                    range: byte_pos..end,
                });
                break;
            }
        }
    }
    Ok(mentions)
}

fn find_unlinked_occurrence(
    original: &str,
    lower: &str,
    needle: &str,
    linked: &[std::ops::Range<usize>],
) -> Option<usize> {
    let mut from = 0usize;
    while let Some(rel) = lower.get(from..)?.find(needle) {
        let pos = from + rel;
        let end = pos + needle.len();
        let inside_link = linked.iter().any(|r| pos < r.end && end > r.start);
        let on_boundary = original.is_char_boundary(pos) && original.is_char_boundary(end);
        if !inside_link && on_boundary {
            return Some(pos);
        }
        from = lower.ceil_char_boundary(pos + 1);
    }
    None
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TitleWikilink {
    pub target: String,
    pub alias: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct LocatedTitleWikilink {
    pub target: String,
    pub alias: Option<String>,
    /// UTF-8 byte range of the full `[[...]]` expression in `source`.
    pub range: std::ops::Range<usize>,
}

/// Extract human-readable `[[Title]]`, `[[Title|Alias]]`, or `[[Title#Heading]]`
/// wikilinks along with their UTF-8 byte ranges in `source`.
pub fn extract_title_wikilinks_with_ranges(source: &str) -> Vec<LocatedTitleWikilink> {
    let mut results = Vec::new();
    let mut in_fence: Option<char> = None;
    let mut line_offset = 0usize;
    for raw_line in source.split_inclusive('\n') {
        let line = raw_line
            .strip_suffix('\n')
            .unwrap_or(raw_line)
            .strip_suffix('\r')
            .unwrap_or_else(|| raw_line.strip_suffix('\n').unwrap_or(raw_line));
        let trimmed = line.trim_start();
        if let Some(fence) = in_fence {
            if trimmed.starts_with(&fence.to_string().repeat(3)) {
                in_fence = None;
            }
            line_offset += raw_line.len();
            continue;
        }
        if trimmed.starts_with("```") {
            in_fence = Some('`');
            line_offset += raw_line.len();
            continue;
        }
        if trimmed.starts_with("~~~") {
            in_fence = Some('~');
            line_offset += raw_line.len();
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut in_code = false;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                in_code = !in_code;
                i += 1;
                continue;
            }
            if !in_code && i + 1 < bytes.len() && bytes[i] == b'[' && bytes[i + 1] == b'[' {
                // Skip embedded images `![[...]]`
                if i > 0 && bytes[i - 1] == b'!' {
                    i += 2;
                    continue;
                }
                let start = i + 2;
                if let Some(rel_end) = line[start..].find("]]") {
                    let raw = line[start..start + rel_end].trim();
                    if !raw.is_empty() && !raw.starts_with("id:") && !raw.contains('\n') {
                        let (target_part, alias) = match raw.split_once('|') {
                            Some((t, a)) => (
                                t.trim(),
                                (!a.trim().is_empty()).then(|| a.trim().to_owned()),
                            ),
                            None => (raw, None),
                        };
                        let target = target_part
                            .split_once('#')
                            .map_or(target_part, |(t, _)| t)
                            .trim();
                        if !target.is_empty() && target.len() <= 160 {
                            results.push(LocatedTitleWikilink {
                                target: target.to_owned(),
                                alias,
                                range: (line_offset + i)..(line_offset + start + rel_end + 2),
                            });
                        }
                    }
                    i = start + rel_end + 2;
                    continue;
                }
            }
            i += 1;
        }
        line_offset += raw_line.len();
    }
    results
}

/// Extract human-readable `[[Title]]`, `[[Title|Alias]]`, or `[[Title#Heading]]`
/// wikilinks while ignoring fenced code blocks, inline code spans, and
/// explicit `[[id:...]]` links.
pub fn extract_title_wikilinks(source: &str) -> Vec<TitleWikilink> {
    extract_title_wikilinks_with_ranges(source)
        .into_iter()
        .map(|link| TitleWikilink {
            target: link.target,
            alias: link.alias,
        })
        .collect()
}

fn derive_title_from_text(doc: &Document, text: Option<&str>) -> String {
    if let Some(text) = text {
        let outline = jwm_markdown::source_outline::from_markdown(text);
        if let Some(first) = outline.headings.first()
            && !first.title.is_empty()
        {
            return first.title.clone();
        }
    }
    doc.path
        .file_stem()
        .or_else(|| doc.path.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| doc.id.clone())
}

fn is_markdown_path(path: &Path) -> bool {
    path.extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown"))
}

fn read_bounded_utf8(path: &Path) -> Option<String> {
    let meta = fs::metadata(path).ok()?;
    if !meta.is_file() || meta.len() > MAX_NOTE_READ_BYTES {
        return None;
    }
    fs::read_to_string(path).ok()
}

fn normalize_key(text: &str) -> String {
    text.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{markdown, text_workspace};

    #[test]
    fn extracts_title_wikilinks_and_ignores_code_and_id_links() {
        let src = concat!(
            "See [[Architecture Overview]] and [[训练记录#第三节|第3节]].\n",
            "Explicit link [[id:0123456789abcdef0123456789abcdef]] is separate.\n",
            "Inline `[[Ignored Inline]]` and image ![[IgnoredImg]].\n",
            "```md\n[[Ignored Fence]]\n```\n",
        );
        let links = extract_title_wikilinks(src);
        assert_eq!(
            links,
            vec![
                TitleWikilink {
                    target: "Architecture Overview".into(),
                    alias: None,
                },
                TitleWikilink {
                    target: "训练记录".into(),
                    alias: Some("第3节".into()),
                },
            ]
        );
    }

    #[test]
    fn builds_space_graph_with_explicit_wikilinks_shared_tags_and_local_neighborhood() {
        let dir =
            std::env::temp_dir().join(format!("jwm-graph-test-{}", markdown::new_id().unwrap()));
        let root = dir.join("notes");
        fs::create_dir_all(&root).unwrap();
        let a_path = root.join("alpha.md");
        let b_path = root.join("beta.md");
        let c_path = root.join("gamma.md");
        fs::write(&b_path, "# Beta Design\n\nDetails about beta.\n").unwrap();
        fs::write(&c_path, "# Gamma Notes\n\nUnlinked note.\n").unwrap();

        let mut store = Store::at(&dir.join("profile")).unwrap();
        let space = store.create_space("Graph").unwrap();
        text_workspace::attach_root(&mut store, space, &root).unwrap();
        let cancel = Cancellation::default();
        let doc_b =
            text_workspace::register_text(&mut store, space, &root, Path::new("beta.md"), &cancel)
                .unwrap()
                .document_id()
                .to_owned();
        let doc_c =
            text_workspace::register_text(&mut store, space, &root, Path::new("gamma.md"), &cancel)
                .unwrap()
                .document_id()
                .to_owned();
        fs::write(
            &a_path,
            format!("# Alpha Hub\n\nLinks to [[Beta Design]] and [[id:{doc_c}]].\n"),
        )
        .unwrap();
        let doc_a =
            text_workspace::register_text(&mut store, space, &root, Path::new("alpha.md"), &cancel)
                .unwrap()
                .document_id()
                .to_owned();

        let graph = KnowledgeGraph::build(&store, space, &Cancellation::default()).unwrap();
        assert_eq!(graph.nodes.len(), 3);
        assert!(graph.edges.iter().any(|e| e.kind == EdgeKind::Wikilink));
        assert!(graph.edges.iter().any(|e| e.kind == EdgeKind::ExplicitLink));
        for node in &graph.nodes {
            assert!(node.x.is_finite() && node.y.is_finite());
            assert!(node.x.abs() <= 1.0 && node.y.abs() <= 1.0);
        }

        let local = graph.local_neighborhood(&doc_b);
        assert_eq!(local.nodes.len(), 2); // Beta + Alpha (1-hop)
        assert!(local.nodes.iter().any(|n| n.document_id == doc_a));
        assert!(local.nodes.iter().any(|n| n.document_id == doc_b));
        assert!(!local.nodes.iter().any(|n| n.document_id == doc_c));

        // Verify unlinked mentions discovery & space/collection management & tag counts
        fs::write(
            &c_path,
            "# Gamma Notes\n\nMentions Beta Design without brackets. #Architecture\n",
        )
        .unwrap();
        let mentions = find_unlinked_mentions(&store, space, &doc_b, &cancel).unwrap();
        assert_eq!(mentions.len(), 1);
        assert_eq!(mentions[0].source_document_id, doc_c);
        assert_eq!(mentions[0].line, 3);

        let tag_counts = store.space_tag_counts(space).unwrap();
        assert!(
            tag_counts
                .iter()
                .any(|(tag, count)| tag == "architecture" && *count == 1)
        );

        let coll = store.create_collection(space, "Initial").unwrap();
        assert!(store.rename_collection(space, coll, "Renamed").unwrap());
        assert_eq!(store.collections(space).unwrap()[0].1, "Renamed");
        assert!(store.delete_collection(space, coll).unwrap());
        assert!(store.collections(space).unwrap().is_empty());

        assert!(store.rename_space(space, "Graph Renamed").unwrap());
        assert!(store.delete_space(space).unwrap());
        assert!(store.spaces().unwrap().is_empty());

        let _ = fs::remove_dir_all(&dir);
    }
}
