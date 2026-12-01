//! 100% deterministic layout engine for the RAG ontological graph.
//! Zero RNG / zero stochasticity: identical `OntologyGraphResponse` inputs always
//! produce bit-identical normalized `(x, y) in [0.08, 0.92]^2` coordinates.

use std::collections::HashMap;
use std::f32::consts::TAU;

use crate::protocol::{GraphEdge, GraphNode, OntologyGraphResponse};

#[derive(Clone, Debug, PartialEq)]
pub struct PositionedNode {
    pub id: String,
    pub label: String,
    pub kind: String,
    pub repo: String,
    pub path: Option<String>,
    pub line: Option<u64>,
    pub center: bool,
    pub x: f32,
    pub y: f32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PositionedEdge {
    pub from_idx: usize,
    pub to_idx: usize,
    pub relation: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GraphLayout {
    pub query: String,
    pub nodes: Vec<PositionedNode>,
    pub edges: Vec<PositionedEdge>,
}

impl GraphLayout {
    pub fn from_response(resp: &OntologyGraphResponse) -> Self {
        if resp.nodes.is_empty() {
            return Self {
                query: resp.query.clone(),
                nodes: Vec::new(),
                edges: Vec::new(),
            };
        }

        // Canonical deterministic ordering before assigning ring angles.
        let mut sorted: Vec<GraphNode> = resp.nodes.clone();
        sorted.sort_by(|a, b| {
            b.center
                .cmp(&a.center)
                .then_with(|| a.repo.cmp(&b.repo))
                .then_with(|| a.kind.cmp(&b.kind))
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| a.id.cmp(&b.id))
        });

        let outer_count = sorted.iter().filter(|n| !n.center).count().max(1);
        let mut nodes: Vec<PositionedNode> = Vec::with_capacity(sorted.len());
        let mut outer_idx = 0usize;

        for node in sorted {
            let (x, y) = if node.center {
                (0.5, 0.5)
            } else {
                let ring = if outer_count > 12 && outer_idx % 2 == 1 {
                    0.37
                } else {
                    0.26
                };
                let angle =
                    -std::f32::consts::FRAC_PI_2 + TAU * (outer_idx as f32) / (outer_count as f32);
                outer_idx += 1;
                (0.5 + ring * angle.cos(), 0.5 + ring * angle.sin())
            };
            nodes.push(PositionedNode {
                id: node.id,
                label: node.label,
                kind: node.kind,
                repo: node.repo,
                path: node.path,
                line: node.line,
                center: node.center,
                x,
                y,
            });
        }

        let id_to_idx: HashMap<&str, usize> = nodes
            .iter()
            .enumerate()
            .map(|(i, n)| (n.id.as_str(), i))
            .collect();

        let mut edges: Vec<PositionedEdge> = Vec::new();
        for GraphEdge { from, to, relation } in &resp.edges {
            if let (Some(&from_idx), Some(&to_idx)) =
                (id_to_idx.get(from.as_str()), id_to_idx.get(to.as_str()))
                && from_idx != to_idx
            {
                edges.push(PositionedEdge {
                    from_idx,
                    to_idx,
                    relation: relation.clone(),
                });
            }
        }

        // Deterministic force refinement (fixed 18 iterations, zero RNG).
        let n = nodes.len();
        if n > 2 {
            let k_rep = 0.0045_f32;
            let k_att = 0.08_f32;
            let mut disp = vec![(0.0_f32, 0.0_f32); n];
            for _ in 0..18 {
                disp.fill((0.0, 0.0));
                for i in 0..n {
                    for j in (i + 1)..n {
                        let dx = nodes[i].x - nodes[j].x;
                        let dy = nodes[i].y - nodes[j].y;
                        let dist_sq = (dx * dx + dy * dy).max(0.0016);
                        let dist = dist_sq.sqrt();
                        let force = k_rep / dist_sq;
                        let fx = (dx / dist) * force;
                        let fy = (dy / dist) * force;
                        disp[i].0 += fx;
                        disp[i].1 += fy;
                        disp[j].0 -= fx;
                        disp[j].1 -= fy;
                    }
                }
                for e in &edges {
                    let dx = nodes[e.to_idx].x - nodes[e.from_idx].x;
                    let dy = nodes[e.to_idx].y - nodes[e.from_idx].y;
                    let fx = dx * k_att;
                    let fy = dy * k_att;
                    disp[e.from_idx].0 += fx;
                    disp[e.from_idx].1 += fy;
                    disp[e.to_idx].0 -= fx;
                    disp[e.to_idx].1 -= fy;
                }
                for i in 0..n {
                    if nodes[i].center {
                        continue;
                    }
                    let (dx, dy) = disp[i];
                    let mag = (dx * dx + dy * dy).sqrt();
                    let step = mag.min(0.025);
                    if mag > 1e-6 {
                        nodes[i].x = (nodes[i].x + (dx / mag) * step).clamp(0.09, 0.91);
                        nodes[i].y = (nodes[i].y + (dy / mag) * step).clamp(0.11, 0.89);
                    }
                }
            }
        }

        Self {
            query: resp.query.clone(),
            nodes,
            edges,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_bit_deterministic_and_stays_in_viewport_bounds() {
        let resp = OntologyGraphResponse {
            query: "FleetConsole".into(),
            available: true,
            center_symbol: None,
            nodes: vec![
                GraphNode {
                    id: "c".into(),
                    label: "FleetConsole".into(),
                    kind: "component".into(),
                    repo: "dashboard".into(),
                    path: Some("src/FleetConsole.tsx".into()),
                    line: Some(12),
                    center: true,
                },
                GraphNode {
                    id: "n1".into(),
                    label: "RoutePlanner".into(),
                    kind: "fn".into(),
                    repo: "core".into(),
                    path: Some("src/routes.ts".into()),
                    line: Some(44),
                    center: false,
                },
                GraphNode {
                    id: "n2".into(),
                    label: "TollDetector".into(),
                    kind: "fn".into(),
                    repo: "core".into(),
                    path: Some("src/tolls.ts".into()),
                    line: Some(80),
                    center: false,
                },
            ],
            edges: vec![
                GraphEdge {
                    from: "c".into(),
                    to: "n1".into(),
                    relation: "calls".into(),
                },
                GraphEdge {
                    from: "c".into(),
                    to: "n2".into(),
                    relation: "reads".into(),
                },
            ],
            error: None,
        };

        let a = GraphLayout::from_response(&resp);
        let b = GraphLayout::from_response(&resp);
        assert_eq!(a, b);
        for node in &a.nodes {
            assert!((0.08..=0.92).contains(&node.x));
            assert!((0.08..=0.92).contains(&node.y));
        }
    }
}
