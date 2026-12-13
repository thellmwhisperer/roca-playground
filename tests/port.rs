#![allow(non_snake_case, clippy::type_complexity)]

pub use roca_playground as pg;

#[path = "port/support.rs"]
mod support;

#[path = "port/sqlrepair.rs"]
mod sqlrepair;

#[path = "port/interpretation.rs"]
mod interpretation;

#[path = "port/reconcile.rs"]
mod reconcile;

#[path = "port/provider.rs"]
mod provider;

#[path = "port/cli.rs"]
mod cli;

#[path = "port/service_llm.rs"]
mod service_llm;

#[path = "port/service_more.rs"]
mod service_more;

#[path = "port/acceptance.rs"]
mod acceptance;
