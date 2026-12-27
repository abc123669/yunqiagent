// SPDX-License-Identifier: BUSL-1.1
// Copyright (c) 2026 云栖 (YunqiAgent). See LICENSE and LICENSE-NOTICE.

//! 依赖感知层次化任务规划图（Dependency-Aware Hierarchical Plan DAG）。
//!
//! 突破传统扁平字符串清单（`todo`）的局限：
//! - 显式建模子目标依赖边（`depends_on`）与编译期/运行时环检测；
//! - 自动推导当前可并行推进的就绪前沿（`ready_nodes()`）；
//! - 某节点失败时仅级联阻塞其下游依赖（`Blocked`），不误伤独立并行分支；
//! - 每节点自带明确 `verification_criteria` 与 `evidence`，并支持跨上下文压缩无损序列化。

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NodeStatus {
    Pending,
    InProgress,
    Done,
    Failed,
    Blocked,
    Skipped,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanNode {
    pub id: String,
    pub title: String,
    pub depends_on: Vec<String>,
    pub status: NodeStatus,
    pub verification_criteria: String,
    pub evidence: Option<String>,
    pub attempts: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PlanDagError {
    #[error("节点 `{0}` 已存在")]
    DuplicateNode(String),
    #[error("节点 `{0}` 依赖了不存在的前置节点 `{1}`")]
    MissingDependency(String, String),
    #[error("依赖图中存在循环依赖，涉及节点 `{0}`")]
    CycleDetected(String),
    #[error("未找到节点 `{0}`")]
    NodeNotFound(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanDag {
    pub goal: String,
    nodes: BTreeMap<String, PlanNode>,
    order: Vec<String>,
}

impl PlanDag {
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            nodes: BTreeMap::new(),
            order: Vec::new(),
        }
    }

    /// 添加一个任务节点并校验依赖完整性与无环性。
    pub fn add_node(
        &mut self,
        id: impl Into<String>,
        title: impl Into<String>,
        depends_on: Vec<String>,
        verification_criteria: impl Into<String>,
    ) -> Result<(), PlanDagError> {
        let id = id.into();
        if self.nodes.contains_key(&id) {
            return Err(PlanDagError::DuplicateNode(id));
        }
        for dep in &depends_on {
            if dep == &id {
                return Err(PlanDagError::CycleDetected(id));
            }
            if !self.nodes.contains_key(dep) {
                return Err(PlanDagError::MissingDependency(id, dep.clone()));
            }
        }
        let node = PlanNode {
            id: id.clone(),
            title: title.into(),
            depends_on,
            status: NodeStatus::Pending,
            verification_criteria: verification_criteria.into(),
            evidence: None,
            attempts: 0,
        };
        self.nodes.insert(id.clone(), node);
        self.order.push(id);
        self.validate_acyclic()?;
        Ok(())
    }

    /// 检测依赖图是否存在有向环（三色 DFS）。
    pub fn validate_acyclic(&self) -> Result<(), PlanDagError> {
        let mut state: BTreeMap<&str, u8> = BTreeMap::new(); // 0=unvisited, 1=visiting, 2=visited
        for id in &self.order {
            if state.get(id.as_str()).copied().unwrap_or(0) == 0 {
                self.dfs_cycle(id, &mut state)?;
            }
        }
        Ok(())
    }

    fn dfs_cycle<'a>(
        &'a self,
        cur: &'a str,
        state: &mut BTreeMap<&'a str, u8>,
    ) -> Result<(), PlanDagError> {
        state.insert(cur, 1);
        if let Some(node) = self.nodes.get(cur) {
            for dep in &node.depends_on {
                match state.get(dep.as_str()).copied().unwrap_or(0) {
                    1 => return Err(PlanDagError::CycleDetected(dep.clone())),
                    0 => self.dfs_cycle(dep, state)?,
                    _ => {}
                }
            }
        }
        state.insert(cur, 2);
        Ok(())
    }

    /// 返回当前全部前置依赖已 `Done` 且自身处于 `Pending` 的可执行前沿节点。
    pub fn ready_nodes(&self) -> Vec<&PlanNode> {
        self.order
            .iter()
            .filter_map(|id| self.nodes.get(id))
            .filter(|n| {
                n.status == NodeStatus::Pending
                    && n.depends_on.iter().all(|dep| {
                        self.nodes
                            .get(dep)
                            .is_some_and(|d| d.status == NodeStatus::Done)
                    })
            })
            .collect()
    }

    pub fn start_node(&mut self, id: &str) -> Result<(), PlanDagError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| PlanDagError::NodeNotFound(id.to_string()))?;
        node.status = NodeStatus::InProgress;
        node.attempts = node.attempts.saturating_add(1);
        Ok(())
    }

    pub fn complete_node(
        &mut self,
        id: &str,
        evidence: impl Into<String>,
    ) -> Result<(), PlanDagError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| PlanDagError::NodeNotFound(id.to_string()))?;
        node.status = NodeStatus::Done;
        node.evidence = Some(evidence.into());
        Ok(())
    }

    /// 标记节点失败并仅级联阻塞依赖它的下游节点，独立分支继续可推进。
    pub fn fail_node(
        &mut self,
        id: &str,
        reason: impl Into<String>,
    ) -> Result<Vec<String>, PlanDagError> {
        let node = self
            .nodes
            .get_mut(id)
            .ok_or_else(|| PlanDagError::NodeNotFound(id.to_string()))?;
        node.status = NodeStatus::Failed;
        node.evidence = Some(reason.into());

        // BFS 找出所有直接或间接依赖 `id` 的下游节点并标为 Blocked
        let mut affected: BTreeSet<String> = BTreeSet::new();
        let mut queue = vec![id.to_string()];
        while let Some(cur) = queue.pop() {
            for cand in self.nodes.values() {
                if cand.depends_on.iter().any(|d| d == &cur) && affected.insert(cand.id.clone()) {
                    queue.push(cand.id.clone());
                }
            }
        }
        let mut blocked = Vec::new();
        for bid in affected {
            if let Some(n) = self.nodes.get_mut(&bid) {
                if n.status == NodeStatus::Pending || n.status == NodeStatus::InProgress {
                    n.status = NodeStatus::Blocked;
                    blocked.push(bid);
                }
            }
        }
        Ok(blocked)
    }

    pub fn completion_ratio(&self) -> f64 {
        if self.nodes.is_empty() {
            return 1.0;
        }
        let done = self
            .nodes
            .values()
            .filter(|n| n.status == NodeStatus::Done)
            .count();
        done as f64 / self.nodes.len() as f64
    }

    pub fn node(&self, id: &str) -> Option<&PlanNode> {
        self.nodes.get(id)
    }

    /// 渲染为紧凑动态区计划视图（供跨压缩检查点保持目标连续性）。
    pub fn render_compact(&self) -> String {
        let mut lines = vec![format!(
            "【层次执行图】{}（进度 {:.0}%）",
            self.goal,
            self.completion_ratio() * 100.0
        )];
        for id in &self.order {
            if let Some(n) = self.nodes.get(id) {
                let icon = match n.status {
                    NodeStatus::Pending => "⬜",
                    NodeStatus::InProgress => "⏳",
                    NodeStatus::Done => "✅",
                    NodeStatus::Failed => "❌",
                    NodeStatus::Blocked => "⛔",
                    NodeStatus::Skipped => "⏭️",
                };
                lines.push(format!("- {icon} [{}] {}", n.id, n.title));
            }
        }
        lines.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dag_computes_ready_frontier_and_isolates_failure_blast_radius() {
        let mut dag = PlanDag::new("发布 v4.0");
        dag.add_node("db", "写迁移 031", vec![], "migration valid")
            .unwrap();
        dag.add_node(
            "mem",
            "实现图谱记忆",
            vec!["db".into()],
            "cargo test -p yq-memory",
        )
        .unwrap();
        dag.add_node("actor", "实现心智理论", vec![], "cargo test -p yq-actor")
            .unwrap();
        dag.add_node(
            "cli",
            "主链路接线",
            vec!["mem".into(), "actor".into()],
            "cargo test --workspace",
        )
        .unwrap();

        let ready0: Vec<&str> = dag.ready_nodes().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ready0, vec!["db", "actor"]);

        // db 失败仅阻塞 mem 与 cli，独立分支 actor 依然可执行！
        let blocked = dag.fail_node("db", "sql syntax").unwrap();
        assert!(blocked.contains(&"mem".to_string()));
        assert!(blocked.contains(&"cli".to_string()));
        assert_eq!(dag.node("actor").unwrap().status, NodeStatus::Pending);
        let ready1: Vec<&str> = dag.ready_nodes().iter().map(|n| n.id.as_str()).collect();
        assert_eq!(ready1, vec!["actor"]);
    }
}
