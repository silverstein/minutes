//! Reusable finite-state model checker for Minutes core state machines.
//!
//! Inspired by Blood's `pkg/verify`: declare a `Model` with initial states,
//! enabled actions, a deterministic step function, and invariant checks, then
//! run [`explore_bfs`] to exhaustively search reachable states. Breadth-first
//! search guarantees that any invariant violation reports a shortest possible
//! counterexample trace.

use std::collections::{HashSet, VecDeque};
use std::fmt::{self, Debug, Write as _};
use std::hash::Hash;

/// One invariant violation emitted by [`Model::check`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvariantFailure {
    /// Short stable identifier for the invariant (e.g. `"notes_immutable_to_agents"`).
    pub invariant: &'static str,
    /// Human-readable explanation of what broke.
    pub detail: String,
}

impl InvariantFailure {
    pub fn new(invariant: &'static str, detail: impl Into<String>) -> Self {
        Self {
            invariant,
            detail: detail.into(),
        }
    }
}

/// A finite-state model suitable for exhaustive BFS exploration.
pub trait Model {
    type State: Clone + Eq + Hash + Debug;
    type Action: Clone + Debug;

    /// Initial states of the system.
    fn init(&self) -> Vec<Self::State>;

    /// Append every action enabled in `state` to `out`.
    fn actions(&self, state: &Self::State, out: &mut Vec<Self::Action>);

    /// Apply `action` to `state`, returning the successor state if the transition
    /// is defined.
    fn step(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State>;

    /// Check all invariants that must hold in `state`, appending any failures
    /// to `broken`.
    fn check(&self, state: &Self::State, broken: &mut Vec<InvariantFailure>);
}

/// Exploration bounds for [`explore_bfs`].
#[derive(Debug, Clone, Copy)]
pub struct ExploreConfig {
    /// Maximum number of distinct states to visit before stopping with [`Verdict::Bounded`].
    pub max_states: usize,
    /// Maximum BFS transition depth from initial states.
    pub max_depth: usize,
}

impl Default for ExploreConfig {
    fn default() -> Self {
        Self {
            max_states: 25_000,
            max_depth: 16,
        }
    }
}

/// One step in a counterexample trace from an initial state to a violating state.
#[derive(Debug, Clone)]
pub struct TraceStep<S, A> {
    /// Action taken to reach `state` (`None` for the initial state).
    pub action: Option<A>,
    /// Resulting state after applying `action`.
    pub state: S,
}

/// Outcome of running [`explore_bfs`].
#[derive(Debug, Clone)]
pub enum Verdict<S, A> {
    /// Every reachable state within the graph was visited and all invariants held.
    Proved {
        states_explored: usize,
        transitions: usize,
        max_depth_reached: usize,
    },
    /// Exploration hit `max_states` or `max_depth` without finding a violation.
    Bounded {
        states_explored: usize,
        transitions: usize,
        max_depth_reached: usize,
    },
    /// An invariant broke; `trace` is a shortest path from an initial state.
    Violated {
        failure: InvariantFailure,
        trace: Vec<TraceStep<S, A>>,
        states_explored: usize,
    },
}

impl<S: Debug, A: Debug> Verdict<S, A> {
    /// Assert that exploration finished exhaustively (`Proved`) with zero violations.
    pub fn assert_proved(&self, model_name: &str) {
        match self {
            Self::Proved { .. } => {}
            Self::Bounded {
                states_explored,
                max_depth_reached,
                ..
            } => panic!(
                "model '{model_name}' was only bounded ({states_explored} states, depth {max_depth_reached}); raise ExploreConfig bounds or tighten state abstraction to prove exhaustively"
            ),
            Self::Violated {
                failure,
                trace,
                states_explored,
            } => panic!(
                "{}",
                format_violation(model_name, failure, trace, *states_explored)
            ),
        }
    }

    /// Assert that no invariant violation was found (accepts both `Proved` and `Bounded`).
    pub fn assert_no_violations(&self, model_name: &str) {
        if let Self::Violated {
            failure,
            trace,
            states_explored,
        } = self
        {
            panic!(
                "{}",
                format_violation(model_name, failure, trace, *states_explored)
            );
        }
    }
}

fn format_violation<S: Debug, A: Debug>(
    model_name: &str,
    failure: &InvariantFailure,
    trace: &[TraceStep<S, A>],
    states_explored: usize,
) -> String {
    let mut out = String::new();
    let _ = writeln!(
        out,
        "model '{model_name}' violated invariant '{}' after exploring {states_explored} states: {}",
        failure.invariant, failure.detail
    );
    let _ = writeln!(out, "shortest counterexample ({} steps):", trace.len());
    for (idx, step) in trace.iter().enumerate() {
        match &step.action {
            None => {
                let _ = writeln!(out, "  [{idx}] INIT => {:?}", step.state);
            }
            Some(action) => {
                let _ = writeln!(out, "  [{idx}] {action:?} => {:?}", step.state);
            }
        }
    }
    out
}

impl<S: Debug, A: Debug> fmt::Display for Verdict<S, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Proved {
                states_explored,
                transitions,
                max_depth_reached,
            } => write!(
                f,
                "Proved ({states_explored} states, {transitions} transitions, depth {max_depth_reached})"
            ),
            Self::Bounded {
                states_explored,
                transitions,
                max_depth_reached,
            } => write!(
                f,
                "Bounded ({states_explored} states, {transitions} transitions, depth {max_depth_reached})"
            ),
            Self::Violated {
                failure,
                trace,
                states_explored,
            } => write!(
                f,
                "{}",
                format_violation("model", failure, trace, *states_explored)
            ),
        }
    }
}

struct Node<S, A> {
    state: S,
    parent: Option<usize>,
    action: Option<A>,
    depth: usize,
}

fn reconstruct_trace<S: Clone, A: Clone>(
    nodes: &[Node<S, A>],
    leaf_idx: usize,
) -> Vec<TraceStep<S, A>> {
    let mut rev = Vec::new();
    let mut cur = Some(leaf_idx);
    while let Some(idx) = cur {
        let node = &nodes[idx];
        rev.push(TraceStep {
            action: node.action.clone(),
            state: node.state.clone(),
        });
        cur = node.parent;
    }
    rev.reverse();
    rev
}

/// Exhaustively explore reachable states of `model` in breadth-first order.
pub fn explore_bfs<M: Model>(model: &M, config: ExploreConfig) -> Verdict<M::State, M::Action> {
    let mut visited: HashSet<M::State> = HashSet::new();
    let mut nodes: Vec<Node<M::State, M::Action>> = Vec::new();
    let mut queue: VecDeque<usize> = VecDeque::new();
    let mut broken: Vec<InvariantFailure> = Vec::new();
    let mut actions: Vec<M::Action> = Vec::new();
    let mut transitions: usize = 0;
    let mut max_depth_reached: usize = 0;
    let mut hit_bound = false;

    for init_state in model.init() {
        if !visited.insert(init_state.clone()) {
            continue;
        }
        let idx = nodes.len();
        nodes.push(Node {
            state: init_state,
            parent: None,
            action: None,
            depth: 0,
        });
        broken.clear();
        model.check(&nodes[idx].state, &mut broken);
        if let Some(failure) = broken.into_iter().next() {
            return Verdict::Violated {
                failure,
                trace: reconstruct_trace(&nodes, idx),
                states_explored: nodes.len(),
            };
        }
        broken = Vec::new();
        queue.push_back(idx);
    }

    while let Some(idx) = queue.pop_front() {
        let depth = nodes[idx].depth;
        if depth >= config.max_depth {
            // Check whether any outgoing transition would still exist beyond max_depth.
            actions.clear();
            model.actions(&nodes[idx].state, &mut actions);
            if !actions.is_empty() {
                hit_bound = true;
            }
            continue;
        }

        actions.clear();
        model.actions(&nodes[idx].state, &mut actions);
        for action in actions.clone() {
            let Some(next_state) = model.step(&nodes[idx].state, &action) else {
                continue;
            };
            transitions += 1;
            if !visited.insert(next_state.clone()) {
                continue;
            }
            if nodes.len() >= config.max_states {
                return Verdict::Bounded {
                    states_explored: nodes.len(),
                    transitions,
                    max_depth_reached,
                };
            }
            let next_depth = depth + 1;
            max_depth_reached = max_depth_reached.max(next_depth);
            let next_idx = nodes.len();
            nodes.push(Node {
                state: next_state,
                parent: Some(idx),
                action: Some(action),
                depth: next_depth,
            });
            broken.clear();
            model.check(&nodes[next_idx].state, &mut broken);
            if let Some(failure) = broken.into_iter().next() {
                return Verdict::Violated {
                    failure,
                    trace: reconstruct_trace(&nodes, next_idx),
                    states_explored: nodes.len(),
                };
            }
            broken = Vec::new();
            queue.push_back(next_idx);
        }
    }

    if hit_bound {
        Verdict::Bounded {
            states_explored: nodes.len(),
            transitions,
            max_depth_reached,
        }
    } else {
        Verdict::Proved {
            states_explored: nodes.len(),
            transitions,
            max_depth_reached,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    enum Door {
        Shut,
        Cleared,
        Open,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    struct AirlockState {
        inner: Door,
        outer: Door,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum AirlockAction {
        Inner,
        Outer,
    }

    struct AirlockModel {
        interlock: bool,
    }

    impl AirlockModel {
        fn advance(door: Door, other: Door, interlock: bool) -> Option<Door> {
            match door {
                Door::Shut => {
                    if other == Door::Open {
                        None
                    } else {
                        Some(Door::Cleared)
                    }
                }
                Door::Cleared => {
                    if interlock && other == Door::Open {
                        None
                    } else {
                        Some(Door::Open)
                    }
                }
                Door::Open => Some(Door::Shut),
            }
        }
    }

    impl Model for AirlockModel {
        type State = AirlockState;
        type Action = AirlockAction;

        fn init(&self) -> Vec<Self::State> {
            vec![AirlockState {
                inner: Door::Shut,
                outer: Door::Shut,
            }]
        }

        fn actions(&self, _state: &Self::State, out: &mut Vec<Self::Action>) {
            out.push(AirlockAction::Inner);
            out.push(AirlockAction::Outer);
        }

        fn step(&self, state: &Self::State, action: &Self::Action) -> Option<Self::State> {
            match action {
                AirlockAction::Inner => Self::advance(state.inner, state.outer, self.interlock)
                    .map(|inner| AirlockState {
                        inner,
                        outer: state.outer,
                    }),
                AirlockAction::Outer => Self::advance(state.outer, state.inner, self.interlock)
                    .map(|outer| AirlockState {
                        inner: state.inner,
                        outer,
                    }),
            }
        }

        fn check(&self, state: &Self::State, broken: &mut Vec<InvariantFailure>) {
            if state.inner == Door::Open && state.outer == Door::Open {
                broken.push(InvariantFailure::new(
                    "both_doors_open",
                    "inner and outer doors opened simultaneously",
                ));
            }
        }
    }

    #[test]
    fn airlock_with_interlock_is_exhaustively_proved() {
        let verdict = explore_bfs(&AirlockModel { interlock: true }, ExploreConfig::default());
        verdict.assert_proved("airlock_interlocked");
        assert!(matches!(
            verdict,
            Verdict::Proved {
                states_explored: 8,
                ..
            }
        ));
    }

    #[test]
    fn airlock_without_interlock_finds_shortest_counterexample() {
        let verdict = explore_bfs(&AirlockModel { interlock: false }, ExploreConfig::default());
        let Verdict::Violated { failure, trace, .. } = verdict else {
            panic!("expected counterexample without interlock");
        };
        assert_eq!(failure.invariant, "both_doors_open");
        // Shortest path: INIT -> clear inner -> clear outer -> open inner -> open outer (5 trace nodes, 4 transitions)
        assert_eq!(trace.len(), 5);
        assert_eq!(
            trace.last().unwrap().state,
            AirlockState {
                inner: Door::Open,
                outer: Door::Open
            }
        );
    }

    #[test]
    fn bounded_exploration_accepts_assert_no_violations() {
        let verdict = explore_bfs(
            &AirlockModel { interlock: true },
            ExploreConfig {
                max_states: 3,
                max_depth: 10,
            },
        );
        assert!(matches!(verdict, Verdict::Bounded { .. }));
        verdict.assert_no_violations("airlock_bounded");
    }
}
