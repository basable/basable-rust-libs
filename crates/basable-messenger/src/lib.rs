//! The runtime half of the basable messenger. Everything else about a
//! messenger is generated at build from `routing.yaml` by
//! `basable-messenger-gen` (the `interfaces` and `messenger` crates of a
//! tenant project).
//!
//! - [`Route`]: the dispatch trait. The generated router implements it once
//!   per declared `(source, message)` pair; the generated sender of each
//!   nanoservice calls it through the router's `*Routes` bound. Static
//!   dispatch: no vtable, no boxing on the common path.
//! - [`boxed`]: the one place a future is boxed. With static dispatch every
//!   route's future is part of the caller's future type, so a cycle in the
//!   route graph is an infinitely sized future; the generator boxes a
//!   feedback set of routes and every other call stays zero-cost.
//! - [`Runtime`], [`ComponentLoops`] and [`Components`]: how the runtime a
//!   binary is assembled on collects every component's loops from the
//!   generated router without the router naming that runtime. The router
//!   implements [`Components`] for every runtime that can read each of its
//!   components; basable-app is one such runtime, [`NoLoops`] (a project
//!   that starts its own loops) another. So the generated `messenger` crate
//!   depends on this crate, not on basable-app.
//!
//! The design (the basable plan, B2/B2b): handlers take `&self`, the
//! concrete router is passed by shared reference into every handler and
//! reconciler, no `Arc<dyn>`; a handler's future is `Send`, so a
//! `std::sync::MutexGuard` held across a send is a compile error.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::future::Future;
use std::pin::Pin;

/// One routed message: how the router dispatches `M` sent by `Source` and
/// answers with `Resp`.
///
/// `Source` is the generated marker type of the sending nanoservice
/// (`interfaces::source::Order`), so the same message sent by two
/// nanoservices is two impls, and a nanoservice sending an undeclared
/// message has no impl to call. `Ctx` is the request context type the
/// project names in `routing.yaml` (`messenger.rust.ctx_type`).
///
/// `Resp` is the response shape the declaration fixes: `Result<T, E>` for a
/// typed 1:1 request, `Result<(), E>` for a fail-fast error fan-out, `()`
/// for a void fan-out.
///
/// The one lifetime `'a` ties the router and the context borrows together
/// so that a boxed route's hidden type, `Pin<Box<dyn Future + Send + 'a>>`,
/// is nameable (two independent borrows would leave the box's lifetime an
/// intersection the opaque type cannot express, E0700). A caller with two
/// different lifetimes coerces both to the shorter.
pub trait Route<M, Resp, Source, Ctx> {
    /// Dispatches `msg` to its handler(s) and returns the response. The
    /// future is `Send`: it captures `&self` and `&ctx`, so the router and
    /// the context are `Sync`.
    fn route<'a>(&'a self, ctx: &'a Ctx, msg: M) -> impl Future<Output = Resp> + Send + 'a;
}

/// A pinned, boxed, `Send` future: what a boxed route returns.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Boxes a route's future. The generator emits this on the routes that close
/// a cycle in `routing.yaml` (reported as `W_ROUTE_CYCLE` at build), which
/// erases the inner future's type and breaks the recursion; nothing else is
/// boxed.
pub fn boxed<'a, F>(future: F) -> BoxFuture<'a, F::Output>
where
    F: Future + Send + 'a,
{
    Box::pin(future)
}

/// The runtime a binary is assembled on, as the generated router sees it:
/// only the type of what it collects from each component. basable-app
/// collects its `Loops` (workers and tickers); [`NoLoops`] collects nothing.
pub trait Runtime: 'static {
    /// What one component hands the runtime.
    type Loops;
}

/// How runtime `Self` gets the loops of a component of type `C` held by the
/// router `R`.
///
/// The impl lives on the runtime, not on the component: a runtime crate
/// writes `impl<R, C: its::Component<R>> ComponentLoops<R, C> for ItsMarker`,
/// which the orphan rule allows because the marker is the runtime crate's
/// own type. The other direction, every `its::Component` also being some
/// messenger trait, is a blanket impl of a foreign trait over an uncovered
/// type parameter (E0210).
pub trait ComponentLoops<R, C>: Runtime {
    /// The loops of `component`, which `router` holds.
    fn loops(component: &'static C, router: &'static R) -> Self::Loops;
}

/// Every component of the router with its loops, one entry per component,
/// named as in `routing.yaml` and in its order. The generated router
/// implements it for every runtime `Rt` that is [`ComponentLoops`] for each
/// of its component types, so a component the runtime cannot read fails
/// the build where the runtime asks for the loops (E0277), never as a loop
/// silently missing at run time.
pub trait Components<Rt: Runtime> {
    /// Each component's name and loops, in `routing.yaml` order.
    fn loops(&'static self) -> Vec<(&'static str, Rt::Loops)>;
}

/// The runtime of a project that starts its loops itself: it collects
/// nothing from any component, so the generated router is usable without
/// basable-app.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoLoops;

impl Runtime for NoLoops {
    type Loops = ();
}

impl<R, C> ComponentLoops<R, C> for NoLoops {
    fn loops(_component: &'static C, _router: &'static R) {}
}

#[cfg(test)]
mod tests {
    use std::task::{Context, Poll, Waker};

    use super::*;

    struct Ctx;
    struct Src;
    struct Router;

    impl Route<u32, u64, Src, Ctx> for Router {
        fn route<'a>(&'a self, _ctx: &'a Ctx, msg: u32) -> impl Future<Output = u64> + Send + 'a {
            boxed(async move { u64::from(msg) * 2 })
        }
    }

    fn assert_send<T: Send>(_: &T) {}

    fn block_on<F: Future>(fut: F) -> F::Output {
        let waker = Waker::noop();
        let mut cx = Context::from_waker(waker);
        let mut fut = std::pin::pin!(fut);
        loop {
            if let Poll::Ready(out) = fut.as_mut().poll(&mut cx) {
                return out;
            }
        }
    }

    #[test]
    fn a_boxed_route_is_a_send_future_with_the_declared_output() {
        let router = Router;
        let ctx = Ctx;
        let fut = <Router as Route<u32, u64, Src, Ctx>>::route(&router, &ctx, 21);
        assert_send(&fut);
        assert_eq!(block_on(fut), 42);
    }

    // A router shaped as the generator writes it: one bound per component
    // type, one entry per component.
    struct Alpha;
    struct Beta(u32);

    struct TwoComponents {
        alpha: Alpha,
        beta: Beta,
    }

    impl<Rt> Components<Rt> for TwoComponents
    where
        Rt: ComponentLoops<Self, Alpha> + ComponentLoops<Self, Beta>,
    {
        fn loops(&'static self) -> Vec<(&'static str, Rt::Loops)> {
            Vec::from([
                (
                    "alpha",
                    <Rt as ComponentLoops<Self, Alpha>>::loops(&self.alpha, self),
                ),
                (
                    "beta",
                    <Rt as ComponentLoops<Self, Beta>>::loops(&self.beta, self),
                ),
            ])
        }
    }

    // A runtime with something to collect, so the test sees each component
    // reached with its own value and the router passed along.
    struct Counting;

    impl Runtime for Counting {
        type Loops = u32;
    }

    impl ComponentLoops<TwoComponents, Alpha> for Counting {
        fn loops(_: &'static Alpha, router: &'static TwoComponents) -> u32 {
            router.beta.0 + 1
        }
    }

    impl ComponentLoops<TwoComponents, Beta> for Counting {
        fn loops(beta: &'static Beta, _: &'static TwoComponents) -> u32 {
            beta.0
        }
    }

    fn leaked() -> &'static TwoComponents {
        Box::leak(Box::new(TwoComponents {
            alpha: Alpha,
            beta: Beta(7),
        }))
    }

    #[test]
    fn no_loops_lists_every_component_in_order_and_collects_nothing() {
        let loops = <TwoComponents as Components<NoLoops>>::loops(leaked());
        assert_eq!(loops, vec![("alpha", ()), ("beta", ())]);
    }

    #[test]
    fn a_runtime_reads_each_component_with_the_router() {
        let loops = <TwoComponents as Components<Counting>>::loops(leaked());
        assert_eq!(loops, vec![("alpha", 8), ("beta", 7)]);
    }
}
