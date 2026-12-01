//! Bounded fan-out: many independent reads, a few at a time, answers in the order asked.
//!
//! A Worker keeps at most six outbound connections open at once and queues the rest, and the
//! Directory serves one request at a time; firing a hundred reads together gains nothing over
//! a handful in flight, while reading them one after another adds every round trip up. This
//! keeps `limit` in flight and answers every result, in the order of `items`.

use futures_util::stream::{self, StreamExt};

/// How many reads a fan-out keeps in flight by default: the Workers runtime's simultaneous
/// open connections.
pub const READS: usize = 6;

/// `work` for each of `items`, at most `limit` (at least one) running at once; the answers in
/// the order of `items`.
pub async fn bounded<I, T, F, Fut>(items: I, limit: usize, work: F) -> Vec<T>
where
    I: IntoIterator,
    F: FnMut(I::Item) -> Fut,
    Fut: std::future::Future<Output = T>,
{
    stream::iter(items)
        .map(work)
        .buffered(limit.max(1))
        .collect()
        .await
}
