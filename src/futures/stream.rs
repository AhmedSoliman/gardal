use std::marker::PhantomPinned;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures::Stream;
use pin_project_lite::pin_project;

use super::timer::{Sleep, sleep};
use crate::Limit;
use crate::storage::TimeStorage;
use crate::{bucket::TokenBucket, clock::Clock};
#[cfg(not(feature = "tokio-hrtime"))]
use tokio::time::Instant;

/// Watches a throttled stream: [`on_wait`](Self::on_wait) is called each time an item has to
/// wait for its tokens. Set one with [`ThrottledStream::observe`] or [`WeightedStream::observe`].
///
/// Any closure that takes a [`Duration`] is an observer. `()`, the default, does nothing.
pub trait ThrottleObserver {
    /// Called when an item takes its tokens and has to wait for them, with how long the bucket
    /// holds it back.
    ///
    /// The wait is known when the tokens are taken, so this is called before the item waits. It
    /// doesn't include time the item then spends waiting for the stream to be polled again.
    fn on_wait(&mut self, wait: Duration);
}

impl ThrottleObserver for () {
    #[inline]
    fn on_wait(&mut self, _wait: Duration) {}
}

impl<F: FnMut(Duration)> ThrottleObserver for F {
    #[inline]
    fn on_wait(&mut self, wait: Duration) {
        self(wait)
    }
}

pin_project! {
    /// A stream that takes one token per item. Created by
    /// [`StreamExt::throttle`](super::StreamExt::throttle).
    ///
    /// See the [module documentation](super) for how throttling works.
    pub struct ThrottledStream<S, ST, C, O = ()>
    where
        S: Stream,
        ST: TimeStorage,
        C: Clock,
    {
        #[pin]
        weighted_stream: WeightedStream<S, ST, C, fn(&S::Item) -> NonZeroU32, O>,
    }
}

impl<S, ST, C> ThrottledStream<S, ST, C>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
{
    /// Throttles `stream` with `bucket`, one token per item. Pass `None` for no throttling.
    ///
    /// Same as [`StreamExt::throttle`](super::StreamExt::throttle).
    pub fn new(stream: S, bucket: impl Into<Option<TokenBucket<ST, C>>>) -> Self {
        let unit_weight_fn: fn(&S::Item) -> NonZeroU32 = |_| NonZeroU32::MIN;
        Self {
            weighted_stream: WeightedStream::new(stream, bucket, unit_weight_fn),
        }
    }
}

impl<S, ST, C, O> ThrottledStream<S, ST, C, O>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
{
    /// Calls `observer` each time an item has to wait for its tokens, replacing any observer set
    /// before. See [`ThrottleObserver`].
    pub fn observe<O2: ThrottleObserver>(self, observer: O2) -> ThrottledStream<S, ST, C, O2> {
        ThrottledStream {
            weighted_stream: self.weighted_stream.observe(observer),
        }
    }

    /// The bucket's limit, or `None` if the stream isn't throttled.
    pub fn limit(&self) -> Option<&Limit> {
        self.weighted_stream.limit()
    }

    /// The tokens the bucket has right now (see
    /// [`TokenBucket::available`](crate::TokenBucket::available)), or `f64::MAX` if the stream
    /// isn't throttled.
    pub fn available(&self) -> f64 {
        self.weighted_stream.available()
    }

    /// Puts tokens back into the bucket (see
    /// [`TokenBucket::add_tokens`](crate::TokenBucket::add_tokens)). Does nothing if the stream
    /// isn't throttled.
    pub fn add_tokens(&self, tokens: impl Into<f64>) {
        self.weighted_stream.add_tokens(tokens)
    }

    /// Returns the inner stream.
    ///
    /// An item that was already taken from the inner stream and is waiting out its delay is
    /// dropped.
    pub fn into_inner(self) -> S {
        self.weighted_stream.into_inner()
    }

    /// The inner stream.
    pub fn inner(&self) -> &S {
        self.weighted_stream.inner()
    }

    /// The inner stream, mutably.
    ///
    /// Be careful not to take items from it directly: those would skip the throttling.
    pub fn inner_mut(&mut self) -> &mut S {
        self.weighted_stream.inner_mut()
    }

    /// The inner stream, pinned and mutable.
    ///
    /// Be careful not to take items from it directly: those would skip the throttling.
    pub fn inner_pin_mut(self: Pin<&mut Self>) -> Pin<&mut S> {
        self.project().weighted_stream.inner_pin_mut()
    }
}

impl<S, ST, C, O> Stream for ThrottledStream<S, ST, C, O>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
    O: ThrottleObserver,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.project().weighted_stream.poll_next(cx)
    }
}

pin_project! {
    /// A stream that takes a chosen number of tokens per item. Created by
    /// [`StreamExt::throttle_weighted`](super::StreamExt::throttle_weighted).
    ///
    /// Tokens are taken when an item comes out of the inner stream, borrowing if the bucket is
    /// short; the item is then held back until the debt is paid. An item heavier than the bucket's
    /// burst is charged the burst. See the [module documentation](super) for more.
    pub struct WeightedStream<S, ST, C, F, O = ()>
    where
        S: Stream,
        ST: TimeStorage,
        C: Clock,
        F: Fn(&S::Item) -> NonZeroU32,
    {
        #[pin]
        stream: S,
        bucket: Option<TokenBucket<ST, C>>,
        weight_fn: F,
        observer: O,
        #[pin]
        delay: Option<Sleep>,
        pending_item: Option<S::Item>,
        // Make sure we are always !Unpin even if using tokio-hrtime for API consistency
        _marker: PhantomPinned,
    }
}

impl<S, ST, C, F> WeightedStream<S, ST, C, F>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
    F: Fn(&S::Item) -> NonZeroU32,
{
    /// Throttles `stream` with `bucket`, taking `weight_fn(&item)` tokens per item. Pass `None` for
    /// no throttling.
    ///
    /// Same as [`StreamExt::throttle_weighted`](super::StreamExt::throttle_weighted), which is
    /// usually more convenient.
    pub fn new(stream: S, bucket: impl Into<Option<TokenBucket<ST, C>>>, weight_fn: F) -> Self {
        Self {
            stream,
            bucket: bucket.into(),
            weight_fn,
            observer: (),
            delay: None,
            pending_item: None,
            _marker: PhantomPinned,
        }
    }
}

impl<S, ST, C, F, O> WeightedStream<S, ST, C, F, O>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
    F: Fn(&S::Item) -> NonZeroU32,
{
    /// Calls `observer` each time an item has to wait for its tokens, replacing any observer set
    /// before. See [`ThrottleObserver`].
    pub fn observe<O2: ThrottleObserver>(self, observer: O2) -> WeightedStream<S, ST, C, F, O2> {
        WeightedStream {
            stream: self.stream,
            bucket: self.bucket,
            weight_fn: self.weight_fn,
            observer,
            delay: self.delay,
            pending_item: self.pending_item,
            _marker: PhantomPinned,
        }
    }

    /// The bucket's limit, or `None` if the stream isn't throttled.
    pub fn limit(&self) -> Option<&Limit> {
        self.bucket.as_ref().map(|b| b.limit())
    }

    /// The tokens the bucket has right now (see
    /// [`TokenBucket::available`](crate::TokenBucket::available)), or `f64::MAX` if the stream
    /// isn't throttled.
    pub fn available(&self) -> f64 {
        if let Some(bucket) = &self.bucket {
            bucket.available()
        } else {
            f64::MAX
        }
    }

    /// Puts tokens back into the bucket (see
    /// [`TokenBucket::add_tokens`](crate::TokenBucket::add_tokens)). Does nothing if the stream
    /// isn't throttled.
    pub fn add_tokens(&self, tokens: impl Into<f64>) {
        if let Some(bucket) = &self.bucket {
            bucket.add_tokens(tokens)
        }
    }

    /// Whether an item is waiting out its delay before being returned.
    pub fn has_pending_item(&self) -> bool {
        self.pending_item.is_some()
    }

    /// Returns the inner stream.
    ///
    /// An item that was already taken from the inner stream and is waiting out its delay is
    /// dropped.
    pub fn into_inner(self) -> S {
        self.stream
    }

    /// The inner stream.
    pub fn inner(&self) -> &S {
        &self.stream
    }

    /// The inner stream, mutably.
    ///
    /// Be careful not to take items from it directly: those would skip the throttling.
    pub fn inner_mut(&mut self) -> &mut S {
        &mut self.stream
    }

    /// The inner stream, pinned and mutable.
    ///
    /// Be careful not to take items from it directly: those would skip the throttling.
    pub fn inner_pin_mut(self: Pin<&mut Self>) -> Pin<&mut S> {
        self.project().stream
    }
}

impl<S, ST, C, F, O> Stream for WeightedStream<S, ST, C, F, O>
where
    S: Stream,
    ST: TimeStorage,
    C: Clock,
    F: Fn(&S::Item) -> NonZeroU32,
    O: ThrottleObserver,
{
    type Item = S::Item;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let mut this = self.project();

        let coop = ready!(tokio::task::coop::poll_proceed(cx));
        if let Some(bucket) = &this.bucket {
            // If we have a pending item and delay, wait for the delay to complete
            if this.pending_item.is_some() {
                if let Some(delay) = this.delay.as_mut().as_pin_mut() {
                    ready!(delay.poll(cx));
                    this.delay.set(None);
                }
                // Return the pending item
                return Poll::Ready(this.pending_item.take());
            }

            // Get the next item from the underlying stream
            let next_item = ready!(this.stream.poll_next(cx));

            match next_item {
                Some(item) => {
                    let weight = (this.weight_fn)(&item);
                    // An item heavier than the burst capacity can never fit in the bucket, so
                    // it is charged the full burst capacity instead of failing.
                    let nap_time = bucket.saturating_borrow_nap(weight);
                    if nap_time <= 0.0 {
                        coop.made_progress();
                        // No delay needed, return item immediately
                        Poll::Ready(Some(item))
                    } else {
                        // Store the item and set up delay
                        *this.pending_item = Some(item);
                        let duration = Duration::from_secs_f64(nap_time);
                        this.observer.on_wait(duration);
                        #[cfg(feature = "tokio-hrtime")]
                        {
                            this.delay.set(Some(sleep(duration)));
                        }
                        #[cfg(not(feature = "tokio-hrtime"))]
                        {
                            if let Some(delay) = this.delay.as_mut().as_pin_mut() {
                                delay.reset(Instant::now() + duration);
                            } else {
                                this.delay.set(Some(sleep(duration)));
                            }
                        }
                        // Wake up to continue polling
                        cx.waker().wake_by_ref();

                        coop.made_progress();
                        Poll::Pending
                    }
                }
                None => Poll::Ready(None),
            }
        } else {
            this.stream.poll_next(cx).map(|item| {
                coop.made_progress();
                item
            })
        }
    }
}

#[cfg(all(test, not(feature = "tokio-hrtime")))]
mod tests {
    use super::*;
    use crate::Limit;
    use crate::clock::TokioClock;
    use crate::storage::local::LocalStorage;
    use std::time::Duration;

    use futures::stream;
    use nonzero_ext::nonzero;
    use tokio_stream::StreamExt;

    /// A bucket that starts empty, so the tests exercise the delays.
    fn empty_bucket(limit: Limit) -> TokenBucket<LocalStorage, TokioClock> {
        TokenBucket::new_empty(limit, TokioClock)
    }

    #[tokio::test(start_paused = true)]
    async fn test_throttled_stream() {
        let start = tokio::time::Instant::now();
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(1u32));
        let bucket = empty_bucket(limit);

        let mut throttled_stream = std::pin::pin!(ThrottledStream::new(stream, bucket));

        let mut results = vec![];
        while let Some(item) = throttled_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        assert!(elapsed >= Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn test_throttled_stream_burst() {
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(3u32));
        let bucket = empty_bucket(limit);

        let mut throttled_stream = std::pin::pin!(ThrottledStream::new(stream, bucket));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = throttled_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        assert!(elapsed >= Duration::from_secs(2));
    }

    #[tokio::test(start_paused = true)]
    async fn test_throttled_stream_all_ready() {
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second(nonzero!(100000u32)).with_burst(nonzero!(1u32));
        let bucket = empty_bucket(limit);

        let mut throttled_stream = std::pin::pin!(ThrottledStream::new(stream, bucket));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = throttled_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        assert!(elapsed < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn test_throttled_slow() {
        let stream = stream::iter(vec![1, 2, 3, 4, 5])
            .throttle(Duration::from_secs(2))
            .chain(stream::iter(vec![6, 7, 8, 9]));
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(3u32));
        let bucket = empty_bucket(limit);

        let mut throttled_stream = std::pin::pin!(ThrottledStream::new(stream, bucket));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = throttled_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5, 6, 7, 8, 9]);
        assert!(elapsed < Duration::from_secs(14));
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_uniform_weight() {
        let start = tokio::time::Instant::now();
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(1u32));
        let bucket = empty_bucket(limit);

        let mut weighted_stream =
            std::pin::pin!(WeightedStream::new(stream, bucket, |_| nonzero!(1u32)));

        let mut results = vec![];
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        assert!(elapsed >= Duration::from_secs(4));
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_variable_weight() {
        let start = tokio::time::Instant::now();
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second_and_burst(nonzero!(2u32), nonzero!(2u32));
        let bucket = empty_bucket(limit);

        let mut weighted_stream = std::pin::pin!(WeightedStream::new(stream, bucket, |&item| {
            if item % 2 == 0 {
                nonzero!(2u32) // Even numbers consume 2 tokens
            } else {
                nonzero!(1u32) // Odd numbers consume 1 token
            }
        }));

        let mut results = vec![];
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        // Total tokens needed: 1 + 2 + 1 + 2 + 1 = 7 tokens
        // With 2 tokens/sec and burst of 2, should take at least 2.5 seconds
        assert!(elapsed >= Duration::from_millis(2500));
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_with_burst() {
        let stream = stream::iter(vec![1, 2, 3, 4, 5]);
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(5u32));
        let bucket = empty_bucket(limit);

        let mut weighted_stream = std::pin::pin!(WeightedStream::new(stream, bucket, |&item| {
            NonZeroU32::new(item as u32).unwrap_or(nonzero!(1u32))
        }));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![1, 2, 3, 4, 5]);
        // Total tokens: 1 + 2 + 3 + 4 + 5 = 15 tokens
        // With burst of 5, first 5 tokens are immediate, then need 10 more at 1/sec
        assert!(elapsed >= Duration::from_secs(10));
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_item_heavier_than_burst() {
        // burst of 5, but the second item weighs 10: it must be charged the burst capacity
        // (5 tokens) instead of panicking with `ExceededBurstCapacity`.
        let stream = stream::iter(vec![5u32, 10, 1]);
        let limit = Limit::per_second_and_burst(nonzero!(5u32), nonzero!(5u32));
        let bucket = TokenBucket::<LocalStorage, _>::new(limit, TokioClock);

        let mut weighted_stream = std::pin::pin!(WeightedStream::new(stream, bucket, |&item| {
            NonZeroU32::new(item).unwrap()
        }));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![5, 10, 1]);
        // starts full (5 tokens): item 5 is free, item 10 is charged 5 (1s of debt), and
        // item 1 adds another 0.2s.
        assert!(elapsed >= Duration::from_millis(1200), "{elapsed:?}");
        assert!(elapsed < Duration::from_millis(1300), "{elapsed:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn test_observer_sees_the_borrowed_wait() {
        use futures::FutureExt;

        // Starts full: the burst of 3 passes, then the 4th item borrows a token and waits 1s.
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(3u32));
        let bucket = TokenBucket::<LocalStorage, _>::new(limit, TokioClock);
        let mut waits = vec![];
        {
            let mut items = std::pin::pin!(
                ThrottledStream::new(stream::iter(1..=5), bucket)
                    .observe(|wait: Duration| waits.push(wait))
            );
            for i in 1..=3 {
                assert_eq!(items.next().now_or_never(), Some(Some(i)));
            }
            assert_eq!(items.next().now_or_never(), None);
            // Nobody polls the stream for 10s, which isn't throttling.
            tokio::time::sleep(Duration::from_secs(10)).await;
            // The bucket has refilled by now, so the 5th item doesn't wait.
            assert_eq!(items.collect::<Vec<_>>().await, vec![4, 5]);
        }
        assert_eq!(waits.len(), 1, "{waits:?}");
        assert!(
            waits[0].abs_diff(Duration::from_secs(1)) < Duration::from_millis(1),
            "{waits:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_empty() {
        let stream = stream::iter(Vec::<i32>::new());
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(1u32));
        let bucket = empty_bucket(limit);

        let mut weighted_stream =
            std::pin::pin!(WeightedStream::new(stream, bucket, |_| nonzero!(1u32)));

        let mut results = vec![];
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }

        assert_eq!(results, Vec::<i32>::new());
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_single_item() {
        let stream = stream::iter(vec![42]);
        let limit = Limit::per_second_and_burst(nonzero!(10u32), nonzero!(10u32));
        let bucket = empty_bucket(limit);

        let mut weighted_stream =
            std::pin::pin!(WeightedStream::new(stream, bucket, |_| nonzero!(3u32)));

        let mut results = vec![];
        let start = tokio::time::Instant::now();
        while let Some(item) = weighted_stream.next().await {
            results.push(item);
        }
        let elapsed = start.elapsed();

        assert_eq!(results, vec![42]);
        // Item should be delivered immediately since we have plenty of burst capacity
        assert!(elapsed < Duration::from_secs(1));
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_expensive_item_delayed() {
        // This test verifies that expensive items are properly delayed before being returned
        let stream = stream::iter(vec![10]); // Single expensive item
        let limit = Limit::per_second_and_burst(nonzero!(1u32), nonzero!(10u32)); // Enough burst for the item
        let bucket = empty_bucket(limit);

        let mut weighted_stream = std::pin::pin!(WeightedStream::new(stream, bucket, |&item| {
            NonZeroU32::new(item as u32).unwrap_or(nonzero!(1u32)) // Item value determines token cost
        }));

        let start = tokio::time::Instant::now();
        let mut results = vec![];
        while let Some(item) = weighted_stream.next().await {
            let elapsed_at_delivery = start.elapsed();
            results.push((item, elapsed_at_delivery));
        }

        assert_eq!(results.len(), 1);
        let (item, delivery_time) = results[0];
        assert_eq!(item, 10);

        // The expensive item (10 tokens) should be delayed significantly
        // The bucket starts empty and refills 1 token per second, so 10 tokens take 10 seconds
        assert!(
            delivery_time >= Duration::from_secs(9),
            ":{delivery_time:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_weighted_stream_mixed_items_correct_timing() {
        // Test that cheap items come quickly and expensive items are delayed appropriately
        let stream = stream::iter(vec![1, 5, 1]); // cheap, expensive, cheap
        let limit = Limit::per_second_and_burst(nonzero!(2u32), nonzero!(10u32)); // Enough burst capacity
        let bucket = empty_bucket(limit);

        let mut weighted_stream = std::pin::pin!(WeightedStream::new(stream, bucket, |&item| {
            NonZeroU32::new(item as u32).unwrap_or(nonzero!(1u32))
        }));

        let start = tokio::time::Instant::now();
        let mut results = vec![];
        while let Some(item) = weighted_stream.next().await {
            let elapsed_at_delivery = start.elapsed();
            results.push((item, elapsed_at_delivery));
        }

        assert_eq!(results.len(), 3);

        // First item (1 token) should be immediate (burst capacity)
        let (item1, time1) = results[0];
        assert_eq!(item1, 1);
        assert!(time1 < Duration::from_secs(1)); // More lenient timing

        // Second item (5 tokens) should be delayed significantly
        let (item2, time2) = results[1];
        assert_eq!(item2, 5);
        // After consuming 1 token, we need 4 more tokens at 2/sec = 2 seconds
        assert!(time2 >= Duration::from_secs(2));

        // Third item (1 token) should come after additional delay
        let (item3, time3) = results[2];
        assert_eq!(item3, 1);
        assert!(time3 > time2);
    }
}
