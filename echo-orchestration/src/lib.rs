//! # echo_orchestration
//!
//! Orchestration layer for the [echo-agent](https://crates.io/crates/echo_agent) framework.
//!
//! ## Modules
//!
//! | Module | Description |
//! |--------|-------------|
//! | [`workflow`] | Graph workflow engine — `GraphBuilder`, `Graph`, streaming events |
//! | [`human_loop`] | Human-in-the-loop approvals — console, webhook, WebSocket, permission pipeline |
//! | [`tasks`] | Revisioned task graphs, DAG execution, scheduling, and progress events |
//! | [`scheduler`] | Cron-based task scheduling — `CronTask`, `SchedulerRunner` |
//! | [`planning`] | Structural validation for revisioned task graphs |
//! | [`runtime`] | Generic turn driver — `AgentTurnDriver`, `TurnRequest`, execution and delivery outcomes |
//!
//! ## Feature Flags
//!
//! - `websocket` — Enable `WebSocketHumanLoopProvider` for WebSocket-based approvals
//! - `sqlite` — Enable `SqliteScheduleStore` for the scheduler business tables
//!
//! Most users should depend on `echo_agent` (the facade crate) instead of
//! depending on `echo_orchestration` directly.

pub mod human_loop;
pub mod planning;
pub mod runtime;
pub mod scheduler;
pub mod tasks;
pub mod workflow;
