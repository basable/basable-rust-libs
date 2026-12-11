//! The runtime a basable nanoservice binary is assembled on. A tenant's
//! `app/src/main.rs` is the whole story:
//!
//! ```text
//! basable_app::tracing::init_json();
//! let cfg = config::Config::load()?;                       // flattens basable_app::Config
//! let app = App::new(cfg.app.clone()).expect_migrations(MIGRATIONS).connect().await?;
//! let catalog = Catalog::new(&app, app.pool::<catalog::Schema>().await?).await;
//! let router: &'static AppMessenger = Box::leak(Box::new(AppMessenger::new(api, catalog, ..)));
//! app.serve()
//!     .connect(api.connect_router(router))
//!     .raw(api.raw_routes(router))
//!     .auth(Validator::kratos(&cfg.kratos_public_url))
//!     .components(router)
//!     .run()
//!     .await
//! ```
//!
//! - [`Config`]: the framework's variables from the environment.
//! - [`App::new`] → [`Unbooted::connect`]: the framework pool with a bounded
//!   wait, the migration-ledger gate, the pubsub bus. [`App::pool`] opens one
//!   [`basable_db::NanoPool`] per stateful nanoservice under the connection
//!   budget.
//! - [`App::serve`] → [`Serve`]: routes, and every component's loops through
//!   [`Serve::components`]; [`Serve::start`] returns a [`Running`] app,
//!   [`Serve::run`] waits for SIGTERM and drains.
//! - [`Component`]: what each component implements, the analogue of a Go
//!   component's `Run`. Its [`Loops`] are processing-object workers (each
//!   woken in process by writes through its store) and [`Ticker`]s; the
//!   default is none. [`AppRuntime`] is basable-app as a messenger
//!   runtime: the generated messenger implements
//!   `basable_messenger::Components<AppRuntime>`, the list of every
//!   component's loops, from `routing.yaml`.
//! - `/healthz` answers while the process lives; `/readyz` once wiring is
//!   done, the database answers and every loop is alive.
//! - [`basable_pubsub::Bus`] through [`App::bus`], this process's replica
//!   on the cross-replica bus: subscribe to a channel, publish to its
//!   subscribers (the directory is the framework migration
//!   `20260101000003_basable_pubsub_directory.sql`; the Deployment passes
//!   `POD_IP`).

#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod boot;
mod component;
mod config;
mod error;
mod serve;
mod ticker;
/// Tracing to stdout: `init_json` for production, `init_pretty` for a
/// terminal.
#[path = "logging.rs"]
pub mod tracing;

pub use boot::{APP_POOL_CONNECTIONS, App, Unbooted};
pub use component::{AppRuntime, Component, Loops};
pub use config::{Config, ConfigError, var};
pub use error::Error;
pub use serve::{Running, Serve};
pub use ticker::{TickFuture, Ticker};

pub use basable_auth::{AuthCtx, Identity, Validator};
pub use basable_connect::{ConnectRouter, request_ctx};
pub use basable_pubsub::Bus;
