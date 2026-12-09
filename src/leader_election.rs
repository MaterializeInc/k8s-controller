use std::error::Error as _;
use std::future::Future;
use std::pin::pin;
use std::time::Duration;

use futures::FutureExt;
use futures::future::{self, Either};
use k8s_openapi::api::coordination::v1::{Lease, LeaseSpec};
use k8s_openapi::apimachinery::pkg::apis::meta::v1::MicroTime;
use k8s_openapi::jiff::Timestamp;
use kube::Client;
use kube::api::{Api, ObjectMeta, PostParams};
use rand::{RngExt, rng};
use tokio::time::{Instant, MissedTickBehavior};
use tracing::{debug, error, info, warn};

/// The wait before the second retry of a lease renewal that keeps timing
/// out, which doubles for each retry after it.
const MIN_TIMEOUT_BACKOFF: Duration = Duration::from_millis(100);

/// Lease-based leader election, allowing multiple replicas of a controller
/// to run while ensuring that only one of them is reconciling at a time.
///
/// This uses a `coordination.k8s.io/v1` [`Lease`] object, following the same
/// protocol (and using the same default timings) as the Kubernetes client-go
/// `leaderelection` package: the leader repeatedly renews the lease, and
/// other candidates take the lease over if the leader fails to renew it for
/// `lease_duration`. Expiry is determined by observing the lease go
/// unchanged for `lease_duration`, rather than by comparing timestamps in
/// the lease against the local clock, so it is robust to clock skew between
/// candidates. Note that this protocol is cooperative: it guarantees mutual
/// exclusion only among candidates that respect the lease.
///
/// The controller's service account needs `get`, `create`, and `update`
/// permissions on `leases` in the `coordination.k8s.io` API group for this
/// to work.
///
/// The `identity` must be non-empty and unique among the candidates for a
/// given lease; the pod name (available in the `HOSTNAME` environment
/// variable, or via the downward API) is a good choice. Beware that
/// candidates for the same lease which share an identity will each mistake
/// the other's renewals for their own and all act as leader simultaneously,
/// so never create multiple `LeaderElection`s in the same process with the
/// same lease name and identity. To have one lease guard several
/// controllers in a process, share a single `LeaderElection` via
/// [`with_lease`](LeaderElection::with_lease) instead.
#[derive(Clone)]
pub struct LeaderElection {
    api: Api<Lease>,
    lease_name: String,
    identity: String,
    lease_duration: Duration,
    renew_deadline: Duration,
    retry_period: Duration,
    renew_request_timeout: Option<Duration>,
}

/// How a call to [`LeaderElection::with_lease`] ended.
#[derive(Debug, PartialEq, Eq)]
pub enum LeaseOutcome<T> {
    /// The future ran to completion with this output while holding the
    /// lease, which was then released.
    Completed(T),
    /// Leadership was lost, and the future was dropped.
    Lost,
    /// Shutdown was requested before the lease was acquired, so the future
    /// never ran.
    Shutdown,
}

impl LeaderElection {
    /// Creates a leader election configuration for the [`Lease`] named
    /// `lease_name` in the given `namespace`, identifying this instance of
    /// the controller as `identity`. The timings default to the client-go
    /// defaults: a lease duration of 15 seconds, a renew deadline of 10
    /// seconds, and a retry period of 2 seconds.
    pub fn new(client: Client, namespace: &str, lease_name: &str, identity: &str) -> Self {
        Self {
            api: Api::namespaced(client, namespace),
            lease_name: lease_name.to_owned(),
            identity: identity.to_owned(),
            lease_duration: Duration::from_secs(15),
            renew_deadline: Duration::from_secs(10),
            retry_period: Duration::from_secs(2),
            renew_request_timeout: None,
        }
    }

    /// Sets how long a non-leader must wait after the last observed change
    /// to the lease before forcibly taking it over. Larger values slow down
    /// failover; smaller values increase the risk that a leader which is
    /// still running (but partitioned from the API server) has not yet
    /// stopped reconciling when the new leader starts. Must be greater than
    /// the renew deadline.
    pub fn with_lease_duration(mut self, lease_duration: Duration) -> Self {
        self.lease_duration = lease_duration;
        self
    }

    /// Sets how long the leader will keep trying to renew the lease before
    /// giving up leadership. Must be less than the lease duration (so that
    /// a leader which cannot reach the API server gives up before another
    /// candidate can take the lease over) and greater than the retry
    /// period.
    pub fn with_renew_deadline(mut self, renew_deadline: Duration) -> Self {
        self.renew_deadline = renew_deadline;
        self
    }

    /// Sets how often candidates poll the lease while waiting to acquire
    /// it, and how often the leader renews it.
    pub fn with_retry_period(mut self, retry_period: Duration) -> Self {
        self.retry_period = retry_period;
        self
    }

    /// Sets how long the leader waits for each attempt to renew the lease
    /// before retrying. The default leaves time for a second attempt after
    /// one that hangs, and an attempt never runs past the renew deadline.
    pub fn with_renew_request_timeout(mut self, renew_request_timeout: Duration) -> Self {
        self.renew_request_timeout = Some(renew_request_timeout);
        self
    }

    fn renew_request_timeout(&self) -> Duration {
        self.renew_request_timeout
            .unwrap_or((self.renew_deadline - self.retry_period) / 2)
    }

    /// Wait until this instance holds the lease, then run `fut` while
    /// renewing the lease in the background.
    ///
    /// If `fut` completes on its own, the lease is voluntarily released
    /// (handing leadership over immediately rather than making the other
    /// candidates wait for it to expire) and its output is returned in
    /// [`LeaseOutcome::Completed`].
    ///
    /// If leadership is lost (because the lease could not be renewed in
    /// time, or was taken over by another candidate), `fut` is dropped,
    /// cancelling its work, and this method returns [`LeaseOutcome::Lost`].
    /// The caller should then promptly either exit the process (letting
    /// Kubernetes restart it) or rejoin the election by calling this method
    /// again. Note that dropping `fut` cancels it cooperatively: work it
    /// has spawned as separate tasks, or blocking code, is not cancelled.
    /// If `fut` does such things, prefer exiting the process so that no
    /// work outlives the lease.
    ///
    /// `shutdown` is for graceful shutdown (for instance, on receiving a
    /// termination signal); pass [`std::future::pending`] if there is none.
    /// If it completes before the lease is acquired, `fut` is never run and
    /// this method returns [`LeaseOutcome::Shutdown`]. A request to acquire
    /// the lease which is in flight at that point is given up to the retry
    /// period to complete, so that a lease it takes is released rather than
    /// left to expire. Prefer this to dropping the future returned by this
    /// method, since a dropped request which was already sent can still
    /// take the lease.
    ///
    /// Once `fut` is running, `shutdown` is no longer watched: `fut` must
    /// itself complete on shutdown (for instance, by giving each controller
    /// the same signal via `graceful_shutdown_on`), which lets it finish
    /// its in-flight work before the lease is released. Since the lease
    /// can be acquired just as `shutdown` completes, `fut` must also handle
    /// being started after shutdown.
    ///
    /// To run a [`Controller`](crate::Controller) under a lease, pass its
    /// [`run`](crate::Controller::run) future; to have one lease guard
    /// several controllers (rather than electing a separate leader per
    /// controller), pass a future that runs all of them, for instance:
    ///
    /// ```ignore
    /// leader_election
    ///     .with_lease(
    ///         shutdown,
    ///         futures::future::join(controller_a.run(), controller_b.run()),
    ///     )
    ///     .await;
    /// ```
    ///
    /// Panics if the configured timings are inconsistent or the identity is
    /// empty.
    pub async fn with_lease<S: Future, F: Future>(
        &self,
        shutdown: S,
        fut: F,
    ) -> LeaseOutcome<F::Output> {
        let Some((lease, acquired_at)) = self.acquire(shutdown).await else {
            return LeaseOutcome::Shutdown;
        };
        let fut = pin!(fut);
        let lost = pin!(self.hold(lease, acquired_at));
        match future::select(fut, lost).await {
            Either::Left((output, _)) => {
                // A hung request must not keep the caller from exiting or
                // rejoining the election. The lease expires on its own.
                if tokio::time::timeout(self.renew_deadline, self.release())
                    .await
                    .is_err()
                {
                    warn!(
                        lease_name = %self.lease_name,
                        "releasing leadership lease did not complete within the renew deadline",
                    );
                }
                LeaseOutcome::Completed(output)
            }
            Either::Right(((), _)) => LeaseOutcome::Lost,
        }
    }

    fn validate(&self) {
        assert!(!self.identity.is_empty(), "identity must not be empty");
        assert!(
            self.renew_deadline < self.lease_duration,
            "renew_deadline must be less than lease_duration"
        );
        assert!(
            self.retry_period < self.renew_deadline,
            "retry_period must be less than renew_deadline"
        );
        assert!(
            !self.renew_request_timeout().is_zero(),
            "renew_request_timeout must not be zero"
        );
        assert!(
            i32::try_from(self.lease_duration.as_secs()).is_ok(),
            "lease_duration must be at most i32::MAX seconds"
        );
    }

    fn lease_duration_seconds(&self) -> i32 {
        i32::try_from(self.lease_duration.as_secs())
            .expect("lease_duration must be at most i32::MAX seconds")
    }

    /// Wait until we hold the lease, returning it as written along with
    /// the instant captured just before the request that acquired it was
    /// sent (the pessimistic time from which renewal deadlines must be
    /// measured; see [`hold`]).
    /// Returns `None`, without holding the lease, if `shutdown` completes
    /// first. Panics if the configured timings are inconsistent or the
    /// identity is empty.
    ///
    /// [`hold`]: LeaderElection::hold
    async fn acquire(&self, shutdown: impl Future) -> Option<(Lease, Instant)> {
        self.validate();
        let mut shutdown = pin!(shutdown);
        info!(
            lease_name = %self.lease_name,
            identity = %self.identity,
            "attempting to acquire leadership lease",
        );
        let mut observed = None;
        loop {
            // checked before starting an attempt, so that an attempt which
            // loses the race below is known to have been started
            if shutdown.as_mut().now_or_never().is_some() {
                return None;
            }
            let started = Instant::now();
            let result = {
                // A hung request must not keep us out of the election. If a
                // timed-out request still takes the lease, the next attempt
                // finds it held by us.
                let attempt = pin!(tokio::time::timeout(
                    self.renew_deadline,
                    self.try_acquire(&mut observed),
                ));
                match future::select(attempt, shutdown.as_mut()).await {
                    Either::Left((result, _)) => result,
                    Either::Right((_, attempt)) => {
                        // dropping the attempt would not stop a request
                        // that was already sent from taking the lease, so
                        // let it land (within reason) and release whatever
                        // it took. both steps are bounded so that an
                        // unreachable API server can't hang shutdown
                        let result = tokio::time::timeout(self.retry_period, attempt).await;
                        if !matches!(result, Ok(Ok(Ok(None))))
                            && tokio::time::timeout(self.retry_period, self.release())
                                .await
                                .is_err()
                        {
                            warn!(
                                lease_name = %self.lease_name,
                                "timed out releasing leadership lease during shutdown",
                            );
                        }
                        return None;
                    }
                }
            };
            match result {
                Err(_) => {
                    warn!(
                        lease_name = %self.lease_name,
                        "attempt to acquire leadership lease did not complete within the renew deadline",
                    );
                }
                Ok(Ok(Some(lease))) => {
                    info!(
                        lease_name = %self.lease_name,
                        identity = %self.identity,
                        "acquired leadership lease",
                    );
                    return Some((lease, started));
                }
                Ok(Ok(None)) => {
                    debug!(
                        lease_name = %self.lease_name,
                        "leadership lease is held by another candidate",
                    );
                }
                // a 401 or 403 will never resolve on its own; it almost
                // always means the service account is missing RBAC
                // permissions on leases, so log it more loudly
                Ok(Err(kube::Error::Api(e))) if e.code == 401 || e.code == 403 => {
                    error!(
                        error = %e,
                        lease_name = %self.lease_name,
                        "not permitted to access the leadership lease; the \
                         service account needs get, create, and update \
                         permissions on leases in coordination.k8s.io",
                    );
                }
                Ok(Err(e)) => {
                    warn!(
                        error = %e,
                        source = e.source(),
                        lease_name = %self.lease_name,
                        "error while trying to acquire leadership lease",
                    );
                }
            }
            // jitter the retry period to avoid thundering herds. the rng is
            // bound separately because holding a `ThreadRng` (which is not
            // `Send`) across the await point would make this future `!Send`
            let jitter = rng().random_range(1.0..1.5);
            let sleep = pin!(tokio::time::sleep(self.retry_period.mul_f64(jitter)));
            if let Either::Right(_) = future::select(sleep, shutdown.as_mut()).await {
                return None;
            }
        }
    }

    /// Try once to acquire the lease, returning it as written if we now
    /// hold it.
    /// `observed` tracks the last seen state of the lease and when we saw
    /// it, so that expiry is measured against our own clock.
    async fn try_acquire(
        &self,
        observed: &mut Option<(LeaseSpec, Instant)>,
    ) -> Result<Option<Lease>, kube::Error> {
        let Some(mut lease) = self.api.get_opt(&self.lease_name).await? else {
            let lease = Lease {
                metadata: ObjectMeta {
                    name: Some(self.lease_name.clone()),
                    ..Default::default()
                },
                spec: Some(next_spec(
                    &self.identity,
                    self.lease_duration_seconds(),
                    None,
                    Timestamp::now(),
                )),
            };
            return match self.api.create(&PostParams::default(), &lease).await {
                Ok(lease) => Ok(Some(lease)),
                // another candidate created the lease first
                Err(kube::Error::Api(e)) if e.code == 409 => Ok(None),
                Err(e) => Err(e),
            };
        };

        let spec = lease.spec.take().unwrap_or_default();
        // a missing or empty holder means the lease was voluntarily
        // released (client-go writes an empty string on release) and can be
        // taken immediately
        let holder = spec.holder_identity.as_deref().filter(|h| !h.is_empty());
        let held_by_us = holder == Some(self.identity.as_str());
        if !held_by_us && holder.is_some() {
            if observed.as_ref().is_none_or(|(last, _)| *last != spec) {
                *observed = Some((spec, Instant::now()));
                return Ok(None);
            }
            let (_, observed_at) = observed.as_ref().unwrap();
            if observed_at.elapsed() < self.lease_duration {
                return Ok(None);
            }
            // the holder has failed to renew the lease for a full
            // lease_duration, so we can take it over
        }
        lease.spec = Some(next_spec(
            &self.identity,
            self.lease_duration_seconds(),
            Some(&spec),
            Timestamp::now(),
        ));
        // replace (rather than patch) so that the write fails with a
        // conflict if another candidate updated the lease since we read it
        match self
            .api
            .replace(&self.lease_name, &PostParams::default(), &lease)
            .await
        {
            Ok(lease) => Ok(Some(lease)),
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Renew the lease until we lose it, then return. Only call this while
    /// holding the lease. `lease` must be the lease as returned by the
    /// request that acquired it, and `last_renew` an instant captured
    /// *before* that request was sent.
    ///
    /// Renewals are measured from before their request is sent: other
    /// candidates start their takeover clocks when they observe the written
    /// lease, which can happen well before we receive the response, so
    /// measuring from the response could extend our renew deadline past
    /// their takeover time.
    async fn hold(&self, lease: Lease, mut last_renew: Instant) {
        let mut written = Some(lease);
        let mut interval = tokio::time::interval(self.retry_period);
        // retry once right after a slow attempt, rather than once for every
        // tick it missed
        interval.set_missed_tick_behavior(MissedTickBehavior::Delay);
        // the first tick completes immediately, and the lease was just
        // renewed by acquiring it
        interval.tick().await;
        let mut timeout_backoff = Duration::ZERO;
        loop {
            // an interval (rather than a sleep) keeps a slow attempt from
            // eating into the renew deadline budget. the wait is bounded so
            // that we give up at the renew deadline, not the tick after it
            let remaining = self.renew_deadline.saturating_sub(last_renew.elapsed());
            if tokio::time::timeout(remaining, interval.tick())
                .await
                .is_err()
            {
                break;
            }
            let remaining = self.renew_deadline.saturating_sub(last_renew.elapsed());
            // an immediate retry can land exactly on the deadline
            if remaining.is_zero() {
                break;
            }
            let started = Instant::now();
            // never let an attempt run past the renew deadline, so that a
            // hung request (the kube client's default read timeout is much
            // longer than the deadline) can't keep us acting as leader
            // after another candidate may have taken over
            match tokio::time::timeout(
                self.renew_request_timeout().min(remaining),
                self.renew(&mut written),
            )
            .await
            {
                Ok(Ok(true)) => {
                    last_renew = started;
                    timeout_backoff = Duration::ZERO;
                }
                Ok(Ok(false)) => {
                    warn!(
                        lease_name = %self.lease_name,
                        identity = %self.identity,
                        "leadership lease was taken by another candidate",
                    );
                    return;
                }
                Ok(Err(e)) => {
                    warn!(
                        error = %e,
                        source = e.source(),
                        lease_name = %self.lease_name,
                        "failed to renew leadership lease",
                    );
                    timeout_backoff = Duration::ZERO;
                }
                Err(_) => {
                    warn!(
                        lease_name = %self.lease_name,
                        "attempt to renew leadership lease timed out",
                    );
                    // waiting for the next tick could leave the retry less
                    // time than this attempt had. later retries back off so
                    // that a short timeout can't flood the API server
                    interval.reset_after(timeout_backoff);
                    timeout_backoff = (timeout_backoff * 2)
                        .max(MIN_TIMEOUT_BACKOFF)
                        .min(self.retry_period);
                }
            }
        }
        warn!(
            lease_name = %self.lease_name,
            identity = %self.identity,
            "failed to renew leadership lease within the renew deadline; giving up leadership",
        );
    }

    /// Try once to renew the lease, returning whether we still hold it.
    /// `written` is the lease as returned by our last write, which lets the
    /// renewal skip reading it unless the write conflicts. It is left empty
    /// if the write does not succeed, so that the next attempt reads it.
    async fn renew(&self, written: &mut Option<Lease>) -> Result<bool, kube::Error> {
        let mut unchanged = written.take();
        loop {
            let skipped_read = unchanged.is_some();
            let mut lease = match unchanged.take() {
                Some(lease) => lease,
                None => match self.api.get_opt(&self.lease_name).await? {
                    Some(lease) => lease,
                    None => return Ok(false),
                },
            };
            let spec = lease.spec.take().unwrap_or_default();
            if spec.holder_identity.as_deref() != Some(self.identity.as_str()) {
                return Ok(false);
            }
            lease.spec = Some(next_spec(
                &self.identity,
                self.lease_duration_seconds(),
                Some(&spec),
                Timestamp::now(),
            ));
            match self
                .api
                .replace(&self.lease_name, &PostParams::default(), &lease)
                .await
            {
                // the lease changed or was deleted since our last write, so
                // read it now to notice in this attempt rather than the next
                Err(kube::Error::Api(e)) if matches!(e.code, 404 | 409) && skipped_read => {}
                result => {
                    *written = Some(result?);
                    return Ok(true);
                }
            }
        }
    }

    /// Voluntarily release the lease if we hold it, allowing another
    /// candidate to take it over immediately rather than waiting for it to
    /// expire. [`with_lease`](LeaderElection::with_lease) does this itself
    /// when its future completes or shutdown is requested, so this is only
    /// needed after dropping the future it returns instead, once the
    /// controller has stopped reconciling. This is
    /// best-effort: errors are logged and ignored, since the lease will
    /// expire on its own regardless.
    pub async fn release(&self) {
        match self.try_release().await {
            Ok(true) => {
                info!(
                    lease_name = %self.lease_name,
                    identity = %self.identity,
                    "released leadership lease",
                );
            }
            Ok(false) => {
                debug!(
                    lease_name = %self.lease_name,
                    "leadership lease is not held by us; nothing to release",
                );
            }
            Err(e) => {
                warn!(
                    error = %e,
                    source = e.source(),
                    lease_name = %self.lease_name,
                    "failed to release leadership lease",
                );
            }
        }
    }

    /// Try once to release the lease, returning whether we released it.
    async fn try_release(&self) -> Result<bool, kube::Error> {
        let Some(mut lease) = self.api.get_opt(&self.lease_name).await? else {
            return Ok(false);
        };
        let spec = lease.spec.take().unwrap_or_default();
        if spec.holder_identity.as_deref() != Some(self.identity.as_str()) {
            return Ok(false);
        }
        lease.spec = Some(released_spec(&spec));
        match self
            .api
            .replace(&self.lease_name, &PostParams::default(), &lease)
            .await
        {
            Ok(_) => Ok(true),
            // another candidate already took the lease over
            Err(kube::Error::Api(e)) if e.code == 409 => Ok(false),
            Err(e) => Err(e),
        }
    }
}

/// Compute the lease spec that makes `identity` the holder, given the
/// previous spec (if the lease already existed).
fn next_spec(
    identity: &str,
    lease_duration_seconds: i32,
    prev: Option<&LeaseSpec>,
    now: Timestamp,
) -> LeaseSpec {
    let now = MicroTime(now);
    let held_by_us = prev.is_some_and(|s| s.holder_identity.as_deref() == Some(identity));
    LeaseSpec {
        holder_identity: Some(identity.to_owned()),
        lease_duration_seconds: Some(lease_duration_seconds),
        acquire_time: if held_by_us {
            prev.and_then(|s| s.acquire_time.clone())
        } else {
            Some(now.clone())
        },
        renew_time: Some(now),
        lease_transitions: match prev {
            None => Some(0),
            Some(s) if held_by_us => s.lease_transitions,
            Some(s) => Some(s.lease_transitions.unwrap_or(0).saturating_add(1)),
        },
        ..Default::default()
    }
}

/// Compute the lease spec that marks the lease as no longer held,
/// preserving the transition count for the next holder to increment.
fn released_spec(prev: &LeaseSpec) -> LeaseSpec {
    LeaseSpec {
        holder_identity: None,
        lease_transitions: prev.lease_transitions,
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;
    use std::sync::{Arc, Mutex};

    use kube::client::Body;
    use serde_json::{Value, json};
    use tokio::sync::oneshot;

    use super::*;
    use crate::test_util::block_on;

    /// A stand-in API server holding a single lease.
    #[derive(Clone, Default)]
    struct LeaseServer {
        lease: Arc<Mutex<Option<Value>>>,
        /// Notified when a write arrives, which is then applied only after
        /// yielding, so that a test can act while the write is in flight.
        write_started: Arc<Mutex<Option<oneshot::Sender<()>>>>,
        /// Makes the next request never receive a response.
        hang_next: Arc<Mutex<bool>>,
        /// Makes every request never receive a response.
        hang_all: Arc<Mutex<bool>>,
        /// Makes the next request receive its response after a delay.
        slow_next: Arc<Mutex<Option<Duration>>>,
        /// The methods of the requests received, in order.
        requests: Arc<Mutex<Vec<http::Method>>>,
        /// Makes the next request receive an internal server error.
        fail_next: Arc<Mutex<bool>>,
    }

    fn status(code: u16, reason: &str) -> Value {
        json!({
            "apiVersion": "v1",
            "kind": "Status",
            "status": "Failure",
            "message": reason,
            "reason": reason,
            "code": code,
        })
    }

    fn resource_version(lease: &Value) -> u64 {
        lease["metadata"]["resourceVersion"]
            .as_str()
            .map_or(0, |version| version.parse().unwrap())
    }

    impl LeaseServer {
        fn held_by(holder: &str) -> Self {
            let server = Self::default();
            *server.lease.lock().unwrap() = Some(json!({
                "apiVersion": "coordination.k8s.io/v1",
                "kind": "Lease",
                "metadata": {"name": "lease"},
                "spec": {"holderIdentity": holder},
            }));
            server
        }

        fn holder(&self) -> Option<String> {
            let lease = self.lease.lock().unwrap();
            lease.as_ref()?["spec"]["holderIdentity"]
                .as_str()
                .map(str::to_owned)
        }

        /// Sets the holder as another client would, changing the lease's
        /// resource version.
        fn set_holder(&self, holder: &str) {
            let mut lease = self.lease.lock().unwrap();
            let lease = lease.as_mut().unwrap();
            lease["spec"]["holderIdentity"] = json!(holder);
            lease["metadata"]["resourceVersion"] = json!((resource_version(lease) + 1).to_string());
        }

        fn leader_election(&self) -> LeaderElection {
            let server = self.clone();
            let service = tower::service_fn(move |req: http::Request<Body>| {
                let server = server.clone();
                async move {
                    let method = req.method().clone();
                    server.requests.lock().unwrap().push(method.clone());
                    if std::mem::take(&mut *server.hang_next.lock().unwrap())
                        || *server.hang_all.lock().unwrap()
                    {
                        future::pending::<()>().await;
                    }
                    let slow = server.slow_next.lock().unwrap().take();
                    if let Some(slow) = slow {
                        tokio::time::sleep(slow).await;
                    }
                    let bytes = req.into_body().collect_bytes().await.unwrap();
                    let (status, response) =
                        if std::mem::take(&mut *server.fail_next.lock().unwrap()) {
                            (500, status(500, "InternalError"))
                        } else if method == http::Method::GET {
                            match server.lease.lock().unwrap().clone() {
                                Some(lease) => (200, lease),
                                None => (404, status(404, "NotFound")),
                            }
                        } else {
                            let write_started = server.write_started.lock().unwrap().take();
                            if let Some(write_started) = write_started {
                                write_started.send(()).unwrap();
                                tokio::task::yield_now().await;
                            }
                            let mut lease: Value = serde_json::from_slice(&bytes).unwrap();
                            let mut stored = server.lease.lock().unwrap();
                            let current = stored.as_ref().map_or(0, resource_version);
                            // like the API server, a write which names a
                            // resource version only applies to that version
                            let expected = &lease["metadata"]["resourceVersion"];
                            if method == http::Method::PUT && stored.is_none() {
                                (404, status(404, "NotFound"))
                            } else if expected.is_null() || resource_version(&lease) == current {
                                lease["metadata"]["resourceVersion"] =
                                    json!((current + 1).to_string());
                                *stored = Some(lease.clone());
                                (200, lease)
                            } else {
                                (409, status(409, "Conflict"))
                            }
                        };
                    let response = http::Response::builder()
                        .status(status)
                        .header("content-type", "application/json")
                        .body(Body::from(serde_json::to_vec(&response).unwrap()))
                        .unwrap();
                    Ok::<_, Infallible>(response)
                }
            });
            LeaderElection::new(Client::new(service, "default"), "default", "lease", "us")
        }
    }

    #[test]
    fn with_lease_runs_and_releases() {
        let server = LeaseServer::default();
        let outcome = block_on(async {
            server
                .leader_election()
                .with_lease(future::pending::<()>(), async { server.holder() })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Completed(Some("us".to_owned())));
        assert_eq!(server.holder(), None);
    }

    #[test]
    fn with_lease_retries_after_hung_acquire_request() {
        let server = LeaseServer::default();
        *server.hang_next.lock().unwrap() = true;
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(Duration::from_millis(50))
                .with_retry_period(Duration::from_millis(10))
                .with_lease(future::pending::<()>(), async { server.holder() })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Completed(Some("us".to_owned())));
    }

    #[test]
    fn with_lease_returns_after_hung_release_request() {
        let server = LeaseServer::default();
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(Duration::from_millis(50))
                .with_retry_period(Duration::from_millis(10))
                .with_lease(future::pending::<()>(), async {
                    *server.hang_next.lock().unwrap() = true;
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Completed(()));
        assert_eq!(server.holder(), Some("us".to_owned()));
    }

    #[test]
    fn with_lease_retries_after_hung_renew_request() {
        let server = LeaseServer::default();
        let renew_deadline = Duration::from_millis(500);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(renew_deadline)
                .with_retry_period(Duration::from_millis(10))
                .with_lease(future::pending::<()>(), async {
                    *server.hang_next.lock().unwrap() = true;
                    tokio::time::sleep(renew_deadline * 2).await;
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Completed(()));
    }

    #[test]
    fn with_lease_retries_right_after_hung_renew_request() {
        let server = LeaseServer::default();
        let retry_period = Duration::from_millis(400);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(Duration::from_millis(500))
                .with_retry_period(retry_period)
                .with_lease(future::pending::<()>(), async {
                    *server.hang_next.lock().unwrap() = true;
                    // the tick after the hung attempt falls past the deadline
                    tokio::time::sleep(retry_period * 2).await;
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Completed(()));
    }

    #[test]
    fn with_lease_backs_off_after_repeated_renew_timeouts() {
        let server = LeaseServer::default();
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(Duration::from_secs(3))
                .with_retry_period(Duration::from_millis(500))
                .with_renew_request_timeout(Duration::from_millis(10))
                .with_lease(future::pending::<()>(), async {
                    server.requests.lock().unwrap().clear();
                    *server.hang_all.lock().unwrap() = true;
                    future::pending::<()>().await
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Lost);
        // an immediate retry, three doubling waits, then three at the cap
        assert_eq!(server.requests.lock().unwrap().len(), 8);
    }

    /// Hangs a renewal, lets the retry fail or succeed, then hangs another
    /// and returns whether that one was retried right away.
    fn retries_right_after_timeout_following(error: bool) -> bool {
        let server = LeaseServer::default();
        let renew_request_timeout = Duration::from_secs(1);
        let retry_period = Duration::from_secs(2);
        block_on(async {
            let outcome = server
                .leader_election()
                .with_retry_period(retry_period)
                .with_renew_request_timeout(renew_request_timeout)
                .with_lease(future::pending::<()>(), async {
                    *server.hang_next.lock().unwrap() = true;
                    *server.fail_next.lock().unwrap() = error;
                    tokio::time::sleep(retry_period * 2).await;
                    server.requests.lock().unwrap().clear();
                    *server.hang_next.lock().unwrap() = true;
                    // the hung renewal starts a retry period after the first
                    // retry, so this ends between an immediate and a
                    // backed-off retry
                    tokio::time::sleep(renew_request_timeout * 2 + MIN_TIMEOUT_BACKOFF / 2).await;
                    server.requests.lock().unwrap().len() > 1
                })
                .await;
            let LeaseOutcome::Completed(retried) = outcome else {
                panic!("lost the lease");
            };
            retried
        })
    }

    #[test]
    fn with_lease_resets_timeout_backoff_after_renewing() {
        assert!(retries_right_after_timeout_following(false));
    }

    #[test]
    fn with_lease_resets_timeout_backoff_after_failed_renew_request() {
        assert!(retries_right_after_timeout_following(true));
    }

    #[test]
    fn with_lease_renews_once_after_slow_renew_request() {
        let server = LeaseServer::default();
        let retry_period = Duration::from_millis(100);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(Duration::from_secs(1))
                .with_retry_period(retry_period)
                .with_lease(future::pending::<()>(), async {
                    server.requests.lock().unwrap().clear();
                    // the response arrives after two more ticks were missed
                    *server.slow_next.lock().unwrap() = Some(retry_period * 5 / 2);
                    tokio::time::sleep(retry_period * 39 / 10).await;
                    let requests = server.requests.lock().unwrap();
                    let writes = requests
                        .iter()
                        .filter(|method| *method == http::Method::PUT);
                    writes.count()
                })
                .await
        });
        // the slow renewal, and a single one to catch up
        assert_eq!(outcome, LeaseOutcome::Completed(2));
    }

    #[test]
    fn with_lease_gives_up_at_renew_deadline_after_hung_renew_request() {
        let server = LeaseServer::default();
        let renew_deadline = Duration::from_millis(500);
        let retry_period = Duration::from_millis(400);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(renew_deadline)
                .with_retry_period(retry_period)
                .with_renew_request_timeout(renew_deadline)
                .with_lease(future::pending::<()>(), async {
                    *server.hang_next.lock().unwrap() = true;
                    tokio::time::sleep(retry_period * 2).await;
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Lost);
    }

    #[test]
    fn with_lease_gives_up_at_renew_deadline_after_failed_renew_request() {
        let server = LeaseServer::default();
        let renew_deadline = Duration::from_millis(500);
        let (outcome, held_for) = block_on(async {
            let acquiring = Instant::now();
            let outcome = server
                .leader_election()
                .with_renew_deadline(renew_deadline)
                .with_retry_period(Duration::from_millis(400))
                .with_lease(future::pending::<()>(), async {
                    *server.fail_next.lock().unwrap() = true;
                    future::pending::<()>().await
                })
                .await;
            (outcome, acquiring.elapsed())
        });
        assert_eq!(outcome, LeaseOutcome::Lost);
        // the tick after the failed attempt falls past the deadline
        assert_eq!(held_for, renew_deadline);
    }

    #[test]
    fn renewals_do_not_read_the_lease() {
        let server = LeaseServer::default();
        let retry_period = Duration::from_millis(10);
        let renewals = block_on(async {
            server
                .leader_election()
                .with_retry_period(retry_period)
                .with_lease(future::pending::<()>(), async {
                    let acquired = server.requests.lock().unwrap().len();
                    tokio::time::sleep(retry_period * 10).await;
                    server.requests.lock().unwrap().split_off(acquired)
                })
                .await
        });
        let LeaseOutcome::Completed(renewals) = renewals else {
            panic!("lost the lease");
        };
        assert!(!renewals.is_empty());
        assert!(renewals.iter().all(|method| method == http::Method::PUT));
    }

    #[test]
    fn renewal_reads_the_lease_after_a_conflict() {
        let server = LeaseServer::default();
        let renew_deadline = Duration::from_millis(500);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(renew_deadline)
                .with_retry_period(Duration::from_millis(400))
                .with_lease(future::pending::<()>(), async {
                    server.set_holder("us");
                    let conflicted = server.requests.lock().unwrap().len();
                    // outlasts the renew deadline, which only a read in the
                    // conflicting attempt can extend: the next tick is past it
                    tokio::time::sleep(renew_deadline + Duration::from_millis(100)).await;
                    server.requests.lock().unwrap().split_off(conflicted)
                })
                .await
        });
        let LeaseOutcome::Completed(requests) = outcome else {
            panic!("lost the lease");
        };
        assert_eq!(
            requests[..3],
            [http::Method::PUT, http::Method::GET, http::Method::PUT]
        );
    }

    #[test]
    fn renewal_does_not_recreate_a_deleted_lease() {
        let server = LeaseServer::default();
        let retry_period = Duration::from_millis(400);
        let (outcome, held_for) = block_on(async {
            let acquiring = Instant::now();
            let outcome = server
                .leader_election()
                .with_renew_deadline(Duration::from_millis(500))
                .with_retry_period(retry_period)
                .with_lease(future::pending::<()>(), async {
                    *server.lease.lock().unwrap() = None;
                    future::pending::<()>().await
                })
                .await;
            (outcome, acquiring.elapsed())
        });
        assert_eq!(outcome, LeaseOutcome::Lost);
        assert!(server.lease.lock().unwrap().is_none());
        // noticed by the first renewal, not at the renew deadline
        assert_eq!(held_for, retry_period);
    }

    #[test]
    fn renewal_reads_the_lease_after_a_hung_write() {
        let server = LeaseServer::default();
        let renew_deadline = Duration::from_millis(500);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_renew_deadline(renew_deadline)
                .with_retry_period(Duration::from_millis(100))
                .with_lease(future::pending::<()>(), async {
                    server.requests.lock().unwrap().clear();
                    *server.hang_next.lock().unwrap() = true;
                    tokio::time::sleep(renew_deadline).await;
                    server.requests.lock().unwrap()[..3].to_vec()
                })
                .await
        });
        assert_eq!(
            outcome,
            LeaseOutcome::Completed(vec![
                http::Method::PUT,
                http::Method::GET,
                http::Method::PUT
            ])
        );
    }

    #[test]
    fn renewal_does_not_overwrite_another_holder() {
        let server = LeaseServer::default();
        let outcome = block_on(async {
            server
                .leader_election()
                .with_retry_period(Duration::from_millis(10))
                .with_lease(future::pending::<()>(), async {
                    server.set_holder("them");
                    future::pending::<()>().await
                })
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Lost);
        assert_eq!(server.holder(), Some("them".to_owned()));
    }

    #[test]
    fn with_lease_stops_waiting_on_shutdown() {
        let server = LeaseServer::held_by("them");
        let (shutdown, shutdown_requested) = oneshot::channel::<()>();
        let outcome = block_on(async {
            let leader_election = server.leader_election();
            let mut waiting = pin!(leader_election.with_lease(shutdown_requested, async {}));
            // the lease is held, so this leaves it sleeping between attempts
            for _ in 0..10 {
                assert!(waiting.as_mut().now_or_never().is_none());
                tokio::task::yield_now().await;
            }
            shutdown.send(()).unwrap();
            waiting.await
        });
        assert_eq!(outcome, LeaseOutcome::Shutdown);
        assert_eq!(server.holder(), Some("them".to_owned()));
    }

    #[test]
    fn with_lease_releases_lease_taken_during_shutdown() {
        let server = LeaseServer::default();
        let (write_started, shutdown) = oneshot::channel();
        *server.write_started.lock().unwrap() = Some(write_started);
        let outcome = block_on(async {
            server
                .leader_election()
                .with_lease(shutdown, async {})
                .await
        });
        assert_eq!(outcome, LeaseOutcome::Shutdown);
        // the write that was in flight landed, and was then released
        let lease = server.lease.lock().unwrap().clone().unwrap();
        assert_eq!(lease["spec"]["leaseTransitions"], 0);
        assert_eq!(server.holder(), None);
    }

    fn now() -> Timestamp {
        "2026-07-22T00:00:00Z".parse().unwrap()
    }

    #[test]
    fn fresh_acquire() {
        let spec = next_spec("us", 15, None, now());
        assert_eq!(spec.holder_identity.as_deref(), Some("us"));
        assert_eq!(spec.lease_duration_seconds, Some(15));
        assert_eq!(spec.acquire_time, Some(MicroTime(now())));
        assert_eq!(spec.renew_time, Some(MicroTime(now())));
        assert_eq!(spec.lease_transitions, Some(0));
    }

    #[test]
    fn renewal_preserves_acquire_time_and_transitions() {
        let acquired: Timestamp = "2026-07-21T00:00:00Z".parse().unwrap();
        let prev = LeaseSpec {
            holder_identity: Some("us".to_owned()),
            lease_duration_seconds: Some(15),
            acquire_time: Some(MicroTime(acquired)),
            renew_time: Some(MicroTime(acquired)),
            lease_transitions: Some(3),
            ..Default::default()
        };
        let spec = next_spec("us", 15, Some(&prev), now());
        assert_eq!(spec.holder_identity.as_deref(), Some("us"));
        assert_eq!(spec.acquire_time, Some(MicroTime(acquired)));
        assert_eq!(spec.renew_time, Some(MicroTime(now())));
        assert_eq!(spec.lease_transitions, Some(3));
    }

    #[test]
    fn takeover_increments_transitions() {
        let prev = LeaseSpec {
            holder_identity: Some("them".to_owned()),
            lease_duration_seconds: Some(15),
            acquire_time: Some(MicroTime(now())),
            renew_time: Some(MicroTime(now())),
            lease_transitions: Some(3),
            ..Default::default()
        };
        let spec = next_spec("us", 15, Some(&prev), now());
        assert_eq!(spec.holder_identity.as_deref(), Some("us"));
        assert_eq!(spec.acquire_time, Some(MicroTime(now())));
        assert_eq!(spec.lease_transitions, Some(4));
    }

    #[test]
    fn release_clears_holder_and_preserves_transitions() {
        let prev = LeaseSpec {
            holder_identity: Some("us".to_owned()),
            lease_duration_seconds: Some(15),
            acquire_time: Some(MicroTime(now())),
            renew_time: Some(MicroTime(now())),
            lease_transitions: Some(3),
            ..Default::default()
        };
        let spec = released_spec(&prev);
        assert_eq!(spec.holder_identity, None);
        assert_eq!(spec.lease_transitions, Some(3));
        assert_eq!(spec.renew_time, None);
    }
}
