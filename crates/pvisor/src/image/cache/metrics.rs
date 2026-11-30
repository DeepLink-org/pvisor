//! Bounded process-local cache request counters for operational inspection.
use super::{Request, Response};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Copy)]
pub(crate) enum RequestKind {
    Open,
    Prepare,
    Read,
    Metadata,
    StatOrList,
    Ping,
    Stats,
}

impl RequestKind {
    pub(crate) fn of(request: &Request) -> Self {
        match request {
            Request::Open { .. } => Self::Open,
            Request::Prepare { .. } => Self::Prepare,
            Request::Read { .. } => Self::Read,
            Request::Metadata { .. } => Self::Metadata,
            Request::Stat { .. } | Request::List { .. } => Self::StatOrList,
            Request::Ping => Self::Ping,
            Request::Stats => Self::Stats,
        }
    }
}

pub(crate) struct Metrics {
    started: Instant,
    requests: AtomicU64,
    opens: AtomicU64,
    open_hits: AtomicU64,
    open_misses: AtomicU64,
    prepares: AtomicU64,
    reads: AtomicU64,
    metadata_reads: AtomicU64,
    stat_or_list: AtomicU64,
    bytes: AtomicU64,
    errors: AtomicU64,
    latency_us: AtomicU64,
    max_latency_us: AtomicU64,
}

impl Metrics {
    pub(crate) fn new() -> Self {
        Self {
            started: Instant::now(),
            requests: AtomicU64::new(0),
            opens: AtomicU64::new(0),
            open_hits: AtomicU64::new(0),
            open_misses: AtomicU64::new(0),
            prepares: AtomicU64::new(0),
            reads: AtomicU64::new(0),
            metadata_reads: AtomicU64::new(0),
            stat_or_list: AtomicU64::new(0),
            bytes: AtomicU64::new(0),
            errors: AtomicU64::new(0),
            latency_us: AtomicU64::new(0),
            max_latency_us: AtomicU64::new(0),
        }
    }

    fn add(counter: &AtomicU64, value: u64) {
        counter.fetch_add(value, Ordering::Relaxed);
    }

    pub(crate) fn observe(
        &self,
        kind: RequestKind,
        open_hit: Option<bool>,
        result: &anyhow::Result<(Response, Vec<u8>)>,
        elapsed: Duration,
    ) {
        Self::add(&self.requests, 1);
        if let Some(hit) = open_hit {
            if hit {
                Self::add(&self.open_hits, 1);
            } else {
                Self::add(&self.open_misses, 1);
            }
        }
        match kind {
            RequestKind::Open => Self::add(&self.opens, 1),
            RequestKind::Prepare => Self::add(&self.prepares, 1),
            RequestKind::Read => Self::add(&self.reads, 1),
            RequestKind::Metadata => Self::add(&self.metadata_reads, 1),
            RequestKind::StatOrList => Self::add(&self.stat_or_list, 1),
            RequestKind::Ping | RequestKind::Stats => {}
        }
        match result {
            Ok((Response::Error { .. }, _)) | Err(_) => Self::add(&self.errors, 1),
            Ok((_, body)) => Self::add(&self.bytes, body.len() as u64),
        }
        let micros = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        Self::add(&self.latency_us, micros);
        self.max_latency_us.fetch_max(micros, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> String {
        let requests = self.requests.load(Ordering::Relaxed);
        let latency = self.latency_us.load(Ordering::Relaxed);
        serde_json::json!({
            "uptime_ms": u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            "requests": requests,
            "opens": self.opens.load(Ordering::Relaxed),
            "open_hits": self.open_hits.load(Ordering::Relaxed),
            "open_misses": self.open_misses.load(Ordering::Relaxed),
            "prepares": self.prepares.load(Ordering::Relaxed),
            "reads": self.reads.load(Ordering::Relaxed),
            "metadata_reads": self.metadata_reads.load(Ordering::Relaxed),
            "stat_or_list": self.stat_or_list.load(Ordering::Relaxed),
            "bytes": self.bytes.load(Ordering::Relaxed),
            "errors": self.errors.load(Ordering::Relaxed),
            "latency_us_total": latency,
            "latency_us_mean": latency.checked_div(requests).unwrap_or(0),
            "latency_us_max": self.max_latency_us.load(Ordering::Relaxed),
        })
        .to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_track_requests_bytes_errors_and_latency() {
        let metrics = Metrics::new();
        metrics.observe(
            RequestKind::Read,
            None,
            &Ok((
                Response::Data {
                    length: 7,
                    sha256: "sha256:00".into(),
                },
                vec![0; 7],
            )),
            Duration::from_micros(11),
        );
        metrics.observe(
            RequestKind::Prepare,
            None,
            &Err(anyhow::anyhow!("boom")),
            Duration::from_micros(5),
        );
        let value: serde_json::Value = serde_json::from_str(&metrics.snapshot()).unwrap();
        assert_eq!(value["requests"], 2);
        assert_eq!(value["reads"], 1);
        assert_eq!(value["prepares"], 1);
        assert_eq!(value["bytes"], 7);
        assert_eq!(value["errors"], 1);
        assert_eq!(value["latency_us_total"], 16);
        assert_eq!(value["latency_us_max"], 11);
        assert_eq!(value["latency_us_mean"], 8);
    }

    #[test]
    fn open_hits_and_misses_are_distinct() {
        let metrics = Metrics::new();
        metrics.observe(
            RequestKind::Open,
            Some(true),
            &Ok((Response::Ready, Vec::new())),
            Duration::ZERO,
        );
        metrics.observe(
            RequestKind::Open,
            Some(false),
            &Ok((Response::Ready, Vec::new())),
            Duration::ZERO,
        );
        let value: serde_json::Value = serde_json::from_str(&metrics.snapshot()).unwrap();
        assert_eq!(value["opens"], 2);
        assert_eq!(value["open_hits"], 1);
        assert_eq!(value["open_misses"], 1);
    }
}
