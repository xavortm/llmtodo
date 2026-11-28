//! Dependencies between issues. A dependency is a `blocks` relation: "A
//! depends on B" is stored as "B blocks A". Depth is the longest chain of
//! open blockers.
//!
//! Every issue read needs `depth` and `has_open_dependents`, and both can
//! depend on a chain through the whole database. So the server reads every
//! `blocks` edge once, computes both values for every issue in Rust, and
//! keeps the result in memory (LLM-216). Each computation visits each issue
//! and edge once. The table `dep_graph_token` holds a random token that
//! triggers replace on every write that can change the graph, so a read
//! rebuilds the graph only after such a write. Before, each page of issues
//! walked its chains again with recursive queries. On one chain of 49,000
//! issues, that took half a second per page.
//!
//! The filters `depends_on` and `closed_blockers_of` walk the same graph
//! (LLM-217). The recursive queries below serve the tree and the cycle check.
//! They use CROSS JOIN, which makes SQLite keep the written join order. Left
//! to itself, its planner starts from `statuses` and walks every issue for
//! each step of the recursion. The walk up needs the index from migration
//! 0007 for the same reason: without it, each step scans every `blocks` row.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex};

use crate::store::backend::Conn;
use llmtodo_api_types::{DepNode, IssueKey, IssueLink};

use crate::error::{ApiError, ApiResult};
use crate::store::backend;
use crate::store::{issues, teams};

/// How deep `issue deps` goes. A node takes two levels of JSON nesting, and
/// serde refuses to read more than 128.
const MAX_TREE_DEPTH: usize = 40;

/// The dependency graph of every live issue, with the values reads need.
/// Only live issues on at least one `blocks` edge appear in it. Each issue
/// has an index, and the lists below are by index.
#[derive(Default)]
struct Graph {
    token: Vec<u8>,
    index: HashMap<String, u32>,
    ids: Vec<String>,
    /// The open blockers of each open issue, in key order.
    blockers: Vec<Vec<u32>>,
    depth: Vec<u32>,
    /// True for a closed issue that an open issue still waits for, directly
    /// or through other closed issues.
    held: Vec<bool>,
    open: Vec<bool>,
    /// Every edge between live issues, open or closed: the issues that wait
    /// for each issue, and the issues each one waits for.
    down: Vec<Vec<u32>>,
    up: Vec<Vec<u32>>,
}

/// The last graph built. One entry is enough: a server has one database.
/// Tests run several servers in one process, and their random tokens never
/// match, so a mix-up costs only a rebuild.
static GRAPH: Mutex<Option<Arc<Graph>>> = Mutex::new(None);

/// Separates the fields in the strings that the graph queries return.
const SEP: char = '\u{1f}';

/// Up to this many issues on edges, the graph looks its issues up by ID.
/// Above it, it scans every live issue.
const SMALL_GRAPH: usize = 5000;

/// A live issue on a `blocks` edge.
struct Node<'a> {
    id: &'a str,
    team_id: &'a str,
    number: i64,
    open: bool,
}

impl Graph {
    /// The current graph, built again when a write changed it since.
    async fn current(conn: &mut Conn) -> ApiResult<Arc<Self>> {
        let token: Vec<u8> = backend::query_scalar("SELECT token FROM dep_graph_token")
            .fetch_one(&mut *conn)
            .await?;
        if let Some(g) = GRAPH.lock().expect("graph cache lock").as_ref()
            && g.token == token
        {
            return Ok(Arc::clone(g));
        }
        // Each query returns one string. sqlx hands over rows one at a time,
        // and 100,000 rows took 100 ms that way, against 15 ms as one string.
        // SQLite's group_concat is string_agg on Postgres. The separator is
        // the unit separator, written into the SQL as a literal.
        let agg = match conn.backend() {
            backend::Backend::Sqlite => "group_concat",
            backend::Backend::Postgres => "string_agg",
        };
        let edges: Option<String> = backend::query_scalar(crate::sql!(
            "SELECT {agg}(from_id || '\u{1f}' || to_id, '\u{1f}')
             FROM relations WHERE type = 'blocks'"
        ))
        .fetch_one(&mut *conn)
        .await?;
        let edges = edges.unwrap_or_default();
        let on_edges: HashSet<&str> = edges.split(SEP).filter(|f| !f.is_empty()).collect();
        // Looking issues up by ID costs about 3 µs each, and a scan of every
        // live issue about 0.4 µs each. So a small graph looks its issues
        // up, and a large one scans.
        let node_fields = format!(
            "{agg}(i.id || '\u{1f}' || i.team_id || '\u{1f}' || i.number || '\u{1f}'
            || CASE WHEN s.type NOT IN ('completed', 'canceled') THEN '1' ELSE '0' END, '\u{1f}')"
        );
        let nodes: Option<String> = if on_edges.is_empty() {
            None
        } else if on_edges.len() <= SMALL_GRAPH {
            let ids: Vec<&str> = on_edges.iter().copied().collect();
            backend::query_scalar(crate::sql!(
                "SELECT {node_fields} FROM json_each(?) j
                 CROSS JOIN issues i ON i.id = j.value
                 CROSS JOIN statuses s ON s.id = i.status_id
                 WHERE i.deleted_at IS NULL"
            ))
            .bind(serde_json::to_string(&ids)?)
            .fetch_one(&mut *conn)
            .await?
        } else {
            backend::query_scalar(crate::sql!(
                "SELECT {node_fields} FROM issues i
                 CROSS JOIN statuses s ON s.id = i.status_id
                 WHERE i.deleted_at IS NULL"
            ))
            .fetch_one(&mut *conn)
            .await?
        };
        let graph = Arc::new(Self::build(
            token,
            &edges,
            nodes.as_deref().unwrap_or(""),
            &on_edges,
        )?);
        *GRAPH.lock().expect("graph cache lock") = Some(Arc::clone(&graph));
        Ok(graph)
    }

    /// Builds the graph from the two query strings. `edges` holds blocker
    /// and issue IDs in turn. `nodes` holds ID, team, number and an open
    /// flag for live issues, and those not in `on_edges` are left out. An
    /// edge to a trashed issue is left out.
    fn build(
        token: Vec<u8>,
        edges: &str,
        nodes: &str,
        on_edges: &HashSet<&str>,
    ) -> ApiResult<Self> {
        let bad = || ApiError::internal("bad dependency graph row");
        let mut list: Vec<Node<'_>> = Vec::new();
        let mut fields = nodes.split(SEP).filter(|f| !f.is_empty());
        while let Some(id) = fields.next() {
            let (Some(team_id), Some(number), Some(open)) =
                (fields.next(), fields.next(), fields.next())
            else {
                return Err(bad());
            };
            if !on_edges.contains(id) {
                continue;
            }
            list.push(Node {
                id,
                team_id,
                number: number.parse().map_err(|_| bad())?,
                open: open == "1",
            });
        }
        // Indexes follow key order, so sorting blockers by index sorts them
        // by key.
        list.sort_unstable_by(|a, b| (a.team_id, a.number).cmp(&(b.team_id, b.number)));
        let index: HashMap<String, u32> = list
            .iter()
            .zip(0u32..)
            .map(|(n, i)| (n.id.to_string(), i))
            .collect();
        let open: Vec<bool> = list.iter().map(|n| n.open).collect();
        let mut blockers: Vec<Vec<u32>> = vec![Vec::new(); list.len()];
        let mut held_edges: Vec<(u32, u32)> = Vec::new();
        let mut down: Vec<Vec<u32>> = vec![Vec::new(); list.len()];
        let mut up: Vec<Vec<u32>> = vec![Vec::new(); list.len()];
        let mut fields = edges.split(SEP).filter(|f| !f.is_empty());
        while let Some(from) = fields.next() {
            let to = fields.next().ok_or_else(bad)?;
            let (Some(&b), Some(&d)) = (index.get(from), index.get(to)) else {
                continue;
            };
            down[b as usize].push(d);
            up[d as usize].push(b);
            if !open[b as usize] {
                held_edges.push((b, d));
            } else if open[d as usize] {
                blockers[d as usize].push(b);
            }
        }
        for list in &mut blockers {
            list.sort_unstable();
        }
        Ok(Self {
            token,
            depth: chain_depths(&blockers),
            held: held_by(&held_edges, &open),
            ids: list.iter().map(|n| n.id.to_string()).collect(),
            index,
            blockers,
            open,
            down,
            up,
        })
    }

    /// The IDs reachable from `seeds` along `next`, through issues whose open
    /// flag is `open`. Seeds with the other flag are skipped. Each issue and
    /// edge is visited once.
    fn reach(&self, seeds: &[u32], next: &[Vec<u32>], open: bool) -> Vec<String> {
        let mut seen = vec![false; self.ids.len()];
        let mut queue: VecDeque<u32> = VecDeque::new();
        let mut found = Vec::new();
        let mut visit = |n: u32, queue: &mut VecDeque<u32>| {
            let i = n as usize;
            if !seen[i] && self.open[i] == open {
                seen[i] = true;
                found.push(self.ids[i].clone());
                queue.push_back(n);
            }
        };
        for &s in seeds {
            visit(s, &mut queue);
        }
        while let Some(n) = queue.pop_front() {
            for &m in &next[n as usize] {
                visit(m, &mut queue);
            }
        }
        found
    }

    fn of(&self, id: &str) -> Option<usize> {
        self.index.get(id).map(|&i| i as usize)
    }
}

/// The keys along the longest chain of open blockers of one issue, as
/// [`Blockers::longest_chain`] gives them, with no blocker links loaded.
/// An issue with no open blockers costs no query but the graph's.
pub async fn longest_chain_of(
    conn: &mut Conn,
    id: &str,
    statuses: &HashMap<String, teams::StatusRow>,
) -> ApiResult<Vec<IssueKey>> {
    let graph = Graph::current(conn).await?;
    let has = graph.of(id).is_some_and(|i| !graph.blockers[i].is_empty());
    if !has {
        return Ok(Vec::new());
    }
    Blockers {
        graph,
        links: HashMap::new(),
    }
    .longest_chain(conn, id, statuses)
    .await
}

/// The open blockers of a set of issues, with the whole graph behind them.
pub struct Blockers {
    graph: Arc<Graph>,
    /// The direct open blockers of the issues asked for.
    links: HashMap<String, IssueLink>,
}

impl Blockers {
    /// Loads the graph, and the short forms of the direct open blockers of
    /// `ids`. A closed or trashed issue has no open blockers.
    pub async fn load(
        conn: &mut Conn,
        ids: &[String],
        statuses: &HashMap<String, teams::StatusRow>,
    ) -> ApiResult<Self> {
        let graph = Graph::current(conn).await?;
        let mut direct: Vec<u32> = ids
            .iter()
            .filter_map(|id| graph.of(id))
            .flat_map(|i| graph.blockers[i].iter().copied())
            .collect();
        direct.sort_unstable();
        direct.dedup();
        let direct: Vec<String> = direct
            .into_iter()
            .map(|b| graph.ids[b as usize].clone())
            .collect();
        let links = issues::link_map_with(conn, &direct, statuses).await?;
        Ok(Self { graph, links })
    }

    pub fn depth(&self, id: &str) -> u32 {
        self.graph.of(id).map_or(0, |i| self.graph.depth[i])
    }

    /// True when `id` is closed and an open issue still waits for it.
    pub fn has_open_dependents(&self, id: &str) -> bool {
        self.graph.of(id).is_some_and(|i| self.graph.held[i])
    }

    pub fn open_blockers(&self, id: &str) -> Vec<IssueLink> {
        self.graph.of(id).map_or_else(Vec::new, |i| {
            self.graph.blockers[i]
                .iter()
                .filter_map(|&b| self.links.get(&self.graph.ids[b as usize]).cloned())
                .collect()
        })
    }

    /// The keys along the longest chain, from the nearest blocker to the
    /// farthest. Between equal chains, the lowest key wins.
    pub async fn longest_chain(
        &self,
        conn: &mut Conn,
        id: &str,
        statuses: &HashMap<String, teams::StatusRow>,
    ) -> ApiResult<Vec<IssueKey>> {
        let g = &self.graph;
        let mut chain: Vec<String> = Vec::new();
        if let Some(start) = g.of(id) {
            let mut seen = vec![false; g.ids.len()];
            seen[start] = true;
            let mut current = start;
            // `max_by_key` keeps the last of equal items, so walk in reverse.
            while let Some(&next) = g.blockers[current]
                .iter()
                .rev()
                .max_by_key(|&&b| g.depth[b as usize])
            {
                let next = next as usize;
                if seen[next] {
                    break;
                }
                seen[next] = true;
                chain.push(g.ids[next].clone());
                current = next;
            }
        }
        Ok(issues::links(conn, &chain, statuses)
            .await?
            .into_iter()
            .map(|l| l.key)
            .collect())
    }
}

/// The longest path below each node, from the blockers of each node. It
/// runs on an explicit stack, so a very long chain cannot overflow the
/// thread's stack. An edge back onto the current path is ignored, so a cycle
/// in old data cannot hang it. Each node and edge is visited once.
fn chain_depths(blockers: &[Vec<u32>]) -> Vec<u32> {
    let mut depth: Vec<Option<u32>> = vec![None; blockers.len()];
    let mut on_path = vec![false; blockers.len()];
    let mut stack: Vec<(usize, usize)> = Vec::new();
    for root in 0..blockers.len() {
        if depth[root].is_some() {
            continue;
        }
        on_path[root] = true;
        stack.push((root, 0));
        while let Some((node, next)) = stack.last_mut() {
            let node = *node;
            if let Some(&blocker) = blockers[node].get(*next) {
                *next += 1;
                let blocker = blocker as usize;
                if depth[blocker].is_none() && !on_path[blocker] {
                    on_path[blocker] = true;
                    stack.push((blocker, 0));
                }
                continue;
            }
            let d = blockers[node]
                .iter()
                .filter_map(|&b| depth[b as usize])
                .map(|d| d + 1)
                .max()
                .unwrap_or(0);
            depth[node] = Some(d);
            on_path[node] = false;
            stack.pop();
        }
    }
    depth.into_iter().map(|d| d.unwrap_or(0)).collect()
}

/// The open, live issues that wait for `start`, directly or through a chain.
/// `start` itself may be closed or trashed. A closed issue ends the chain.
/// It reads the in-memory graph (LLM-217).
pub async fn dependents(conn: &mut Conn, start: &str) -> ApiResult<Vec<String>> {
    let graph = Graph::current(conn).await?;
    let seeds = neighbors(conn, &graph, start, Direction::Blocks).await?;
    let mut found = graph.reach(&seeds, &graph.down, true);
    found.retain(|id| id != start);
    Ok(found)
}

/// [`dependents`] and [`closed_blockers`] of every issue in `refs`, in one
/// list. `refs` holds keys or issue IDs, and those that name no issue are
/// skipped. The cost does not grow with the number of refs: one statement
/// resolves them, the graph costs its token, and one more statement reads
/// the edges of starts outside the graph, only when there are some
/// (LLM-648).
pub async fn dependents_of(conn: &mut Conn, refs: &[String]) -> ApiResult<Vec<String>> {
    let starts = resolve_refs(conn, refs).await?;
    if starts.is_empty() {
        return Ok(Vec::new());
    }
    let graph = Graph::current(conn).await?;
    let (mut down, mut up) = (Vec::new(), Vec::new());
    let mut outside = Vec::new();
    for s in &starts {
        match graph.of(s) {
            Some(i) => {
                down.extend_from_slice(&graph.down[i]);
                up.extend_from_slice(&graph.up[i]);
            }
            None => outside.push(s.clone()),
        }
    }
    if !outside.is_empty() {
        // A trashed start still has its edges in `relations`. `true` marks
        // an issue that waits for the start, `false` one it waits for.
        let edges: Vec<(String, bool)> = backend::query_as(
            "SELECT to_id, TRUE FROM relations WHERE type = 'blocks' AND from_id IN (SELECT value FROM json_each(?))
             UNION ALL
             SELECT from_id, FALSE FROM relations WHERE type = 'blocks' AND to_id IN (SELECT value FROM json_each(?))",
        )
        .bind(serde_json::to_string(&outside)?)
        .bind(serde_json::to_string(&outside)?)
        .fetch_all(&mut *conn)
        .await?;
        for (id, waits) in edges {
            if let Some(&n) = graph.index.get(&id) {
                if waits { down.push(n) } else { up.push(n) }
            }
        }
    }
    // The first walk visits only open issues and the second only closed
    // ones, so no issue comes twice. A start comes back only when another
    // start's walk reaches it, as it would in that start's own query: the
    // graph has no cycles, so no walk reaches its own start.
    let mut found = graph.reach(&down, &graph.down, true);
    found.extend(graph.reach(&up, &graph.up, false));
    Ok(found)
}

/// The issue IDs that `refs` name, as [`issues::resolve_id`] reads each
/// one, in one statement. Refs that name no issue are left out.
async fn resolve_refs(conn: &mut Conn, refs: &[String]) -> ApiResult<Vec<String>> {
    let (mut keys, mut ids) = (Vec::new(), Vec::new());
    for r in refs {
        let r = r.trim();
        match r.parse::<IssueKey>() {
            Ok(key) => keys.push(key.to_string()),
            Err(_) => ids.push(r.to_string()),
        }
    }
    if keys.is_empty() && ids.is_empty() {
        return Ok(Vec::new());
    }
    Ok(backend::query_scalar(
        "SELECT issue_id FROM issue_keys WHERE key IN (SELECT value FROM json_each(?))
         UNION
         SELECT id FROM issues WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(&keys)?)
    .bind(serde_json::to_string(&ids)?)
    .fetch_all(&mut *conn)
    .await?)
}

/// The direct neighbors of `start` in the graph, in one direction. An issue
/// outside the graph, such as a trashed one, still has its edges in
/// `relations`, so those are read directly.
async fn neighbors(
    conn: &mut Conn,
    graph: &Graph,
    start: &str,
    direction: Direction,
) -> ApiResult<Vec<u32>> {
    if let Some(i) = graph.of(start) {
        return Ok(match direction {
            Direction::Blocks => graph.down[i].clone(),
            Direction::DependsOn => graph.up[i].clone(),
        });
    }
    let sql = match direction {
        Direction::Blocks => "SELECT to_id FROM relations WHERE type = 'blocks' AND from_id = ?",
        Direction::DependsOn => "SELECT from_id FROM relations WHERE type = 'blocks' AND to_id = ?",
    };
    let ids: Vec<String> = backend::query_scalar(sql)
        .bind(start)
        .fetch_all(&mut *conn)
        .await?;
    Ok(ids
        .iter()
        .filter_map(|id| graph.index.get(id).copied())
        .collect())
}

/// The closed issues held by an open dependent, from (closed blocker,
/// dependent) edges and the open flag of each node. A closed blocker of a
/// held issue is held too.
fn held_by(edges: &[(u32, u32)], open: &[bool]) -> Vec<bool> {
    let mut up: Vec<Vec<u32>> = vec![Vec::new(); open.len()];
    let mut held = vec![false; open.len()];
    let mut queue: VecDeque<u32> = VecDeque::new();
    for &(blocker, dependent) in edges {
        if open[dependent as usize] {
            if !held[blocker as usize] {
                held[blocker as usize] = true;
                queue.push_back(blocker);
            }
        } else {
            up[dependent as usize].push(blocker);
        }
    }
    while let Some(node) = queue.pop_front() {
        for &b in &up[node as usize] {
            if !held[b as usize] {
                held[b as usize] = true;
                queue.push_back(b);
            }
        }
    }
    held
}

/// The closed, live issues that `start` waits for, directly or through
/// other closed issues. `start` itself is left out. It reads the in-memory
/// graph (LLM-217).
pub async fn closed_blockers(conn: &mut Conn, start: &str) -> ApiResult<Vec<String>> {
    let graph = Graph::current(conn).await?;
    let seeds = neighbors(conn, &graph, start, Direction::DependsOn).await?;
    let mut found = graph.reach(&seeds, &graph.up, false);
    found.retain(|id| id != start);
    Ok(found)
}

/// The keys on a shortest `blocks` path from `start` to `target`, both ends
/// included. Closed and trashed issues count: reopening one must not be able
/// to complete a cycle.
pub async fn blocks_path(
    conn: &mut Conn,
    start: &str,
    target: &str,
) -> ApiResult<Option<Vec<String>>> {
    let rows: Vec<(String, String)> = backend::query_as(
        "WITH RECURSIVE reach(id) AS (
            SELECT ?
            UNION
            SELECT r.to_id FROM reach CROSS JOIN relations r ON r.from_id = reach.id AND r.type = 'blocks'
         )
         SELECT r.from_id, r.to_id FROM reach
         CROSS JOIN relations r ON r.from_id = reach.id AND r.type = 'blocks'",
    )
    .bind(start)
    .fetch_all(&mut *conn)
    .await?;
    let mut next: HashMap<&str, Vec<&str>> = HashMap::new();
    for (from, to) in &rows {
        next.entry(from).or_default().push(to);
    }
    let Some(path) = shortest_path(&next, start, target) else {
        return Ok(None);
    };
    let ids: Vec<String> = path.iter().map(ToString::to_string).collect();
    let keys: HashMap<String, String> = backend::query_as(
        "SELECT id, key FROM issues WHERE id IN (SELECT value FROM json_each(?))",
    )
    .bind(serde_json::to_string(&ids)?)
    .fetch_all(&mut *conn)
    .await?
    .into_iter()
    .collect();
    Ok(Some(
        ids.iter().filter_map(|id| keys.get(id).cloned()).collect(),
    ))
}

fn shortest_path<'a>(
    next: &HashMap<&'a str, Vec<&'a str>>,
    start: &'a str,
    target: &'a str,
) -> Option<Vec<&'a str>> {
    let mut came_from: HashMap<&str, &str> = HashMap::new();
    let mut queue = VecDeque::from([start]);
    while let Some(node) = queue.pop_front() {
        if node == target {
            let mut path = vec![node];
            let mut at = node;
            while let Some(prev) = came_from.get(at) {
                path.push(prev);
                at = prev;
            }
            path.reverse();
            return Some(path);
        }
        for n in next.get(node).into_iter().flatten() {
            if *n != start && !came_from.contains_key(n) {
                came_from.insert(n, node);
                queue.push_back(n);
            }
        }
    }
    None
}

#[derive(Clone, Copy)]
enum Direction {
    DependsOn,
    Blocks,
}

/// Every edge reachable from `root` in one direction, as (issue, neighbor).
/// Neighbors come in key order. Trashed issues are left out, and closed ones
/// too with `open_only`.
async fn walk(
    conn: &mut Conn,
    root: &str,
    direction: Direction,
    open_only: bool,
) -> ApiResult<Vec<(String, String)>> {
    let (near, far) = match direction {
        Direction::DependsOn => ("to_id", "from_id"),
        Direction::Blocks => ("from_id", "to_id"),
    };
    let filter = "n.deleted_at IS NULL AND (? = 0 OR s.type NOT IN ('completed', 'canceled'))";
    let join = format!(
        "CROSS JOIN relations r ON r.{near} = walk.id AND r.type = 'blocks'
         CROSS JOIN issues n ON n.id = r.{far}
         CROSS JOIN statuses s ON s.id = n.status_id"
    );
    Ok(backend::query_as(crate::sql!(
        "WITH RECURSIVE walk(id) AS (
            SELECT ?
            UNION
            SELECT n.id FROM walk {join} WHERE {filter}
         )
         SELECT walk.id, n.id FROM walk {join} WHERE {filter}
         ORDER BY n.team_id, n.number"
    ))
    .bind(root)
    .bind(open_only)
    .bind(open_only)
    .fetch_all(&mut *conn)
    .await?)
}

/// The dependency tree around `root`, in both directions.
pub async fn tree(conn: &mut Conn, root: &str, open_only: bool) -> ApiResult<DepNode> {
    let up = walk(conn, root, Direction::DependsOn, open_only).await?;
    let down = walk(conn, root, Direction::Blocks, open_only).await?;
    let mut ids: Vec<String> = vec![root.to_string()];
    let mut seen: HashSet<&str> = HashSet::from([root]);
    for (a, b) in up.iter().chain(&down) {
        for id in [a, b] {
            if seen.insert(id) {
                ids.push(id.clone());
            }
        }
    }
    let statuses = teams::status_map(conn).await?;
    let links = issues::link_map_with(conn, &ids, &statuses).await?;
    let blockers = Blockers::load(conn, &ids, &statuses).await?;
    let builder = TreeBuilder {
        links: &links,
        blockers: &blockers,
    };
    let mut node = builder.node(root)?;
    node.depends_on = builder.children(
        root,
        &adjacency(&up),
        Direction::DependsOn,
        &mut HashSet::from([root.to_string()]),
        1,
    )?;
    node.blocks = builder.children(
        root,
        &adjacency(&down),
        Direction::Blocks,
        &mut HashSet::from([root.to_string()]),
        1,
    )?;
    Ok(node)
}

fn adjacency(edges: &[(String, String)]) -> HashMap<&str, Vec<&str>> {
    let mut map: HashMap<&str, Vec<&str>> = HashMap::new();
    for (a, b) in edges {
        map.entry(a).or_default().push(b);
    }
    map
}

struct TreeBuilder<'a> {
    links: &'a HashMap<String, IssueLink>,
    blockers: &'a Blockers,
}

impl TreeBuilder<'_> {
    fn node(&self, id: &str) -> ApiResult<DepNode> {
        let issue = self
            .links
            .get(id)
            .cloned()
            .ok_or_else(|| ApiError::not_found("issue", id))?;
        Ok(DepNode {
            issue,
            depth: self.blockers.depth(id),
            depends_on: Vec::new(),
            blocks: Vec::new(),
            truncated: false,
        })
    }

    /// Each issue expands once per direction. A later copy is marked
    /// truncated, so a graph where chains share blockers stays small.
    fn children(
        &self,
        id: &str,
        next: &HashMap<&str, Vec<&str>>,
        direction: Direction,
        seen: &mut HashSet<String>,
        level: usize,
    ) -> ApiResult<Vec<DepNode>> {
        let mut out = Vec::new();
        for child in next.get(id).into_iter().flatten() {
            let mut node = self.node(child)?;
            let has_more = next.get(child).is_some_and(|c| !c.is_empty());
            if seen.insert(child.to_string()) && level < MAX_TREE_DEPTH {
                let below = self.children(child, next, direction, seen, level + 1)?;
                match direction {
                    Direction::DependsOn => node.depends_on = below,
                    Direction::Blocks => node.blocks = below,
                }
            } else {
                node.truncated = has_more;
            }
            out.push(node);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Blockers by index, from (issue, blockers) pairs over `n` nodes.
    fn blockers(n: usize, list: &[(u32, &[u32])]) -> Vec<Vec<u32>> {
        let mut out = vec![Vec::new(); n];
        for (a, b) in list {
            out[*a as usize] = b.to_vec();
        }
        out
    }

    #[test]
    fn depth_is_the_longest_chain() {
        let d = chain_depths(&blockers(3, &[(0, &[1]), (1, &[2])]));
        assert_eq!(d, vec![2, 1, 0]);
    }

    #[test]
    fn a_shared_blocker_counts_by_the_longest_way() {
        // 0 waits for 1 and 2, and 1 also waits for 2.
        let d = chain_depths(&blockers(3, &[(0, &[2, 1]), (1, &[2])]));
        assert_eq!(d[0], 2);
    }

    #[test]
    fn a_cycle_in_old_data_ends() {
        let d = chain_depths(&blockers(2, &[(0, &[1]), (1, &[0])]));
        assert!(d[0] <= 1 && d[1] <= 1);
    }

    #[test]
    fn a_very_long_chain_does_not_overflow() {
        let n = 200_000u32;
        let b: Vec<Vec<u32>> = (0..n)
            .map(|i| if i + 1 < n { vec![i + 1] } else { Vec::new() })
            .collect();
        assert_eq!(chain_depths(&b)[0], 199_999);
    }

    #[test]
    fn a_closed_chain_is_held_through_closed_issues() {
        // 0 and 1 are closed, 2 is open: 0 blocks 1, and 1 blocks 2. 3 is
        // closed, and only a closed issue waits for it.
        let open = [false, false, true, false];
        let held = held_by(&[(0, 1), (1, 2), (3, 0)], &open);
        assert_eq!(held, vec![true, true, false, true]);
        let held = held_by(&[(3, 0)], &open);
        assert_eq!(held, vec![false; 4]);
    }

    #[test]
    fn the_graph_keeps_blockers_in_key_order_and_skips_trashed_issues() {
        let s = SEP;
        // b2 and b10 block x. Key order puts number 2 before 10. "gone" is
        // trashed, so it is not in the nodes.
        let nodes = format!("x{s}t{s}1{s}1{s}b10{s}t{s}10{s}1{s}b2{s}t{s}2{s}1");
        let edges = format!("b10{s}x{s}b2{s}x{s}gone{s}x");
        let on_edges: HashSet<&str> = edges.split(s).collect();
        let g = Graph::build(Vec::new(), &edges, &nodes, &on_edges).unwrap();
        let x = g.of("x").unwrap();
        let names: Vec<&str> = g.blockers[x]
            .iter()
            .map(|&b| g.ids[b as usize].as_str())
            .collect();
        assert_eq!(names, vec!["b2", "b10"]);
        assert_eq!(g.depth[x], 1);
    }

    #[test]
    fn the_shortest_path_names_each_step() {
        let next = HashMap::from([("a", vec!["b", "x"]), ("b", vec!["c"]), ("x", vec!["c"])]);
        assert_eq!(shortest_path(&next, "a", "c").unwrap().len(), 3);
        assert_eq!(shortest_path(&next, "c", "a"), None);
    }
}
