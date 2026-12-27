//! Usage figures over the SOAP flavour of the VIM API (`POST /sdk`).
//!
//! vCenter 7 has performance counters only there: the Automation REST API
//! lacks them and VI/JSON starts with vCenter 8.0 U1. Read-only calls:
//! `Login`, `RetrieveProperties`, `QueryPerf`.

use std::fmt::Write as _;

use chrono::{DateTime, Datelike, SecondsFormat, TimeZone, Utc};
use hos_core::IntegrationError;
use hos_core::integrations::virt::{
    BandwidthUsage, MetricSample, MetricsHistory, MetricsRange, VmMetrics,
};
use hos_core::secret::SecretString;
use quick_xml::events::Event;
use reqwest::header::{CONTENT_TYPE, COOKIE, HeaderValue, SET_COOKIE};

use super::{PROVIDER, VmwareProvider};
use crate::http::{RawResponse, execute, join_path, map_reqwest_error, redact};

const COOKIE_NAME: &str = "vmware_soap_session";
/// `KBps` counters → bytes/s.
const KIB: f64 = 1024.0;
/// Sample spacing of the per-host real-time statistics (kept for an hour).
const REALTIME_SECS: u32 = 20;
/// Sample spacing of vCenter's "past month" roll-up.
const MONTH_SECS: u32 = 7200;

/// Ids of the performance counters used here; they differ per vCenter.
#[derive(Debug, Clone, Default)]
pub(super) struct Counters {
    cpu: Option<u32>,
    memory: Option<u32>,
    net_in: Option<u32>,
    net_out: Option<u32>,
    net_total: Option<u32>,
    disk_read: Option<u32>,
    disk_write: Option<u32>,
}

impl Counters {
    fn parse(root: &El) -> Self {
        let mut out = Self::default();
        for c in root.all("PerfCounterInfo") {
            let Some(id) = c.text_at(&["key"]).and_then(|k| k.parse().ok()) else {
                continue;
            };
            let slot = match (
                c.text_at(&["groupInfo", "key"]),
                c.text_at(&["nameInfo", "key"]),
                c.text_at(&["rollupType"]),
            ) {
                (Some("cpu"), Some("usage"), Some("average")) => &mut out.cpu,
                (Some("mem"), Some("usage"), Some("average")) => &mut out.memory,
                (Some("net"), Some("bytesRx"), Some("average")) => &mut out.net_in,
                (Some("net"), Some("bytesTx"), Some("average")) => &mut out.net_out,
                (Some("net"), Some("usage"), Some("average")) => &mut out.net_total,
                (Some("disk"), Some("read"), Some("average")) => &mut out.disk_read,
                (Some("disk"), Some("write"), Some("average")) => &mut out.disk_write,
                _ => continue,
            };
            *slot = Some(id);
        }
        out
    }
}

/// One `QueryPerf` specification.
struct Query<'a> {
    counters: &'a [Option<u32>],
    interval: u32,
    since: Option<DateTime<Utc>>,
    max_samples: Option<u32>,
}

/// Samples of one queried specification.
#[derive(Debug, Default)]
struct Perf {
    times: Vec<DateTime<Utc>>,
    /// Counter id → one value per entry of `times`.
    series: Vec<(u32, Vec<Option<f64>>)>,
}

impl Perf {
    fn parse(entity: &El) -> Self {
        Self {
            times: entity
                .children("sampleInfo")
                .filter_map(|s| s.text_at(&["timestamp"]))
                .filter_map(|t| DateTime::parse_from_rfc3339(t).ok())
                .map(|t| t.with_timezone(&Utc))
                .collect(),
            series: entity
                .children("value")
                .filter_map(|v| {
                    let id = v.text_at(&["id", "counterId"])?.parse().ok()?;
                    let values = v
                        .children("value")
                        // -1: no reading for this interval.
                        .map(|x| x.text.trim().parse::<f64>().ok().filter(|n| *n >= 0.0))
                        .collect();
                    Some((id, values))
                })
                .collect(),
        }
    }

    fn at(&self, counter: Option<u32>, i: usize) -> Option<f64> {
        let id = counter?;
        let (_, values) = self.series.iter().find(|(c, _)| *c == id)?;
        values.get(i).copied().flatten()
    }

    /// Newest reading of a counter.
    fn latest(&self, counter: Option<u32>) -> Option<f64> {
        (0..self.times.len())
            .rev()
            .find_map(|i| self.at(counter, i))
    }
}

impl VmwareProvider {
    async fn soap_post(
        &self,
        body: &str,
        cookie: Option<&SecretString>,
    ) -> Result<RawResponse, IntegrationError> {
        let envelope = format!(
            "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
             <soapenv:Envelope xmlns:soapenv=\"http://schemas.xmlsoap.org/soap/envelope/\">\
             <soapenv:Body>{body}</soapenv:Body></soapenv:Envelope>"
        );
        let mut request = self
            .http
            .post(join_path(&self.base, &["sdk"])?)
            .header(CONTENT_TYPE, "text/xml; charset=utf-8")
            .header("SOAPAction", "urn:vim25/6.7")
            .body(envelope);
        if let Some(cookie) = cookie {
            let mut value = HeaderValue::from_str(cookie.expose_str())
                .map_err(|_| IntegrationError::Transport("invalid session cookie".into()))?;
            value.set_sensitive(true);
            request = request.header(COOKIE, value);
        }
        let request = request.build().map_err(map_reqwest_error)?;
        // Every SOAP fault is an HTTP 500: a blind retry would repeat it.
        execute(&self.http, request, false, &self.retry, PROVIDER).await
    }

    fn soap_error(&self, raw: &RawResponse) -> IntegrationError {
        let text = String::from_utf8_lossy(&raw.body);
        let fault = El::parse(&text)
            .ok()
            .and_then(|r| r.all("faultstring").first().map(|f| f.text.clone()))
            .filter(|f| !f.trim().is_empty())
            .unwrap_or_else(|| raw.status_text());
        let message = redact(fault.trim(), &[self.password.expose_str()]);
        if text.contains("InvalidLogin")
            || text.contains("NotAuthenticated")
            || text.contains("NoPermission")
        {
            IntegrationError::Auth(message)
        } else if text.contains("ManagedObjectNotFound") {
            IntegrationError::NotFound(message)
        } else {
            raw.status_error(message, None)
        }
    }

    async fn soap_session(&self) -> Result<SecretString, IntegrationError> {
        let mut guard = self.soap_session.lock().await;
        if let Some(s) = guard.as_ref() {
            return Ok(s.clone());
        }
        let raw = self
            .soap_post(
                &format!(
                    "<Login xmlns=\"urn:vim25\"><_this type=\"SessionManager\">SessionManager</_this>\
                     <userName>{}</userName><password>{}</password></Login>",
                    escape(&self.username),
                    escape(self.password.expose_str())
                ),
                None,
            )
            .await?;
        if !raw.is_success() {
            return Err(self.soap_error(&raw));
        }
        let cookie = raw
            .headers
            .get_all(SET_COOKIE)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .filter_map(|v| v.split(';').next())
            .map(str::trim)
            .find(|v| v.starts_with(COOKIE_NAME))
            .ok_or_else(|| {
                IntegrationError::Transport("the vCenter login returned no session cookie".into())
            })?;
        let cookie = SecretString::from(cookie.to_owned());
        *guard = Some(cookie.clone());
        Ok(cookie)
    }

    /// Runs a read-only VIM call; an expired session is renewed once.
    async fn soap(&self, body: &str) -> Result<El, IntegrationError> {
        for attempt in 0..2 {
            let session = self.soap_session().await?;
            let raw = self.soap_post(body, Some(&session)).await?;
            if raw.is_success() {
                return El::parse(&String::from_utf8_lossy(&raw.body));
            }
            let expired = String::from_utf8_lossy(&raw.body).contains("NotAuthenticated");
            if !(expired && attempt == 0) {
                return Err(self.soap_error(&raw));
            }
            let mut guard = self.soap_session.lock().await;
            if guard.as_ref() == Some(&session) {
                *guard = None;
            }
        }
        Err(IntegrationError::Auth(
            "vCenter session could not be re-established".into(),
        ))
    }

    async fn soap_properties(
        &self,
        kind: &str,
        id: &str,
        paths: &[&str],
    ) -> Result<El, IntegrationError> {
        let paths = paths.iter().fold(String::new(), |mut out, p| {
            let _ = write!(out, "<pathSet>{p}</pathSet>");
            out
        });
        self.soap(&format!(
            "<RetrieveProperties xmlns=\"urn:vim25\">\
             <_this type=\"PropertyCollector\">propertyCollector</_this><specSet>\
             <propSet><type>{kind}</type>{paths}</propSet>\
             <objectSet><obj type=\"{kind}\">{}</obj></objectSet>\
             </specSet></RetrieveProperties>",
            escape(id)
        ))
        .await
    }

    async fn soap_counters(&self) -> Result<&Counters, IntegrationError> {
        self.counters
            .get_or_try_init(|| async {
                let root = self
                    .soap_properties("PerformanceManager", "PerfMgr", &["perfCounter"])
                    .await?;
                Ok(Counters::parse(&root))
            })
            .await
    }

    /// One [`Perf`] per query that has data, tagged with its interval.
    async fn soap_perf(
        &self,
        vm: &str,
        queries: &[Query<'_>],
    ) -> Result<Vec<(u32, Perf)>, IntegrationError> {
        let mut out = Vec::new();
        for q in queries {
            let mut spec = format!("<entity type=\"VirtualMachine\">{}</entity>", escape(vm));
            if let Some(since) = q.since {
                let _ = write!(
                    spec,
                    "<startTime>{}</startTime>",
                    since.to_rfc3339_opts(SecondsFormat::Secs, true)
                );
            }
            if let Some(n) = q.max_samples {
                let _ = write!(spec, "<maxSample>{n}</maxSample>");
            }
            let mut any = false;
            for id in q.counters.iter().flatten() {
                any = true;
                let _ = write!(
                    spec,
                    "<metricId><counterId>{id}</counterId><instance></instance></metricId>"
                );
            }
            if !any {
                continue;
            }
            let root = self
                .soap(&format!(
                    "<QueryPerf xmlns=\"urn:vim25\"><_this type=\"PerformanceManager\">PerfMgr</_this>\
                     <querySpec>{spec}<intervalId>{}</intervalId><format>normal</format></querySpec>\
                     </QueryPerf>",
                    q.interval
                ))
                .await?;
            if let Some(entity) = root.all("returnval").first() {
                out.push((q.interval, Perf::parse(entity)));
            }
        }
        Ok(out)
    }

    /// Fills the live figures the REST API does not have.
    pub(super) async fn soap_live(
        &self,
        vm: &str,
        m: &mut VmMetrics,
    ) -> Result<(), IntegrationError> {
        let root = self
            .soap_properties(
                "VirtualMachine",
                vm,
                &[
                    "guest.disk",
                    "summary.quickStats",
                    "summary.runtime.maxCpuUsage",
                ],
            )
            .await?;
        let quick = property(&root, "summary.quickStats");
        let quick_num = |k: &str| quick.and_then(|q| q.text_at(&[k])).and_then(number);
        let max_cpu = property(&root, "summary.runtime.maxCpuUsage")
            .and_then(|v| number(&v.text))
            .filter(|n| *n > 0.0);
        m.cpu_usage_percent = quick_num("overallCpuUsage")
            .zip(max_cpu)
            .map(|(used, max)| (used / max * 100.0).clamp(0.0, 100.0));
        m.memory_used_mb = quick_num("guestMemoryUsage").map(|v| v as u64);
        m.uptime_secs = quick_num("uptimeSeconds").map(|v| v as u64);
        // Volumes as the guest sees them (VMware Tools); several mount
        // points of one volume are not a concern of the provided templates.
        let mut used = 0.0;
        let mut seen = false;
        for d in property(&root, "guest.disk")
            .into_iter()
            .flat_map(|v| v.children("GuestDiskInfo"))
        {
            if let (Some(capacity), Some(free)) = (
                d.text_at(&["capacity"]).and_then(number),
                d.text_at(&["freeSpace"]).and_then(number),
            ) {
                used += (capacity - free).max(0.0);
                seen = true;
            }
        }
        m.disk_used_gb = seen.then(|| crate::util::bytes_to_gib_f64(used));

        let c = self.soap_counters().await?;
        let now = Utc::now();
        let live = [c.net_in, c.net_out, c.disk_read, c.disk_write];
        let traffic = [c.net_total];
        let perf = self
            .soap_perf(
                vm,
                &[
                    Query {
                        counters: &live,
                        interval: REALTIME_SECS,
                        since: None,
                        max_samples: Some(1),
                    },
                    Query {
                        counters: &traffic,
                        interval: MONTH_SECS,
                        since: Some(month_start(now)),
                        max_samples: None,
                    },
                ],
            )
            .await?;
        for (interval, p) in &perf {
            if *interval == REALTIME_SECS {
                let rate = |id| p.latest(id).map(|v| v * KIB);
                m.net_in_bps = rate(c.net_in);
                m.net_out_bps = rate(c.net_out);
                m.disk_read_bps = rate(c.disk_read);
                m.disk_write_bps = rate(c.disk_write);
            } else {
                m.bandwidth_used_gb = Some(traffic_gb(p, c.net_total));
            }
        }
        Ok(())
    }

    pub(super) async fn soap_history(
        &self,
        vm: &str,
        range: MetricsRange,
    ) -> Result<MetricsHistory, IntegrationError> {
        let c = self.soap_counters().await?;
        let memory = self
            .soap_properties("VirtualMachine", vm, &["summary.config.memorySizeMB"])
            .await?;
        let total_mb =
            property(&memory, "summary.config.memorySizeMB").and_then(|v| number(&v.text));
        let interval = match range {
            MetricsRange::Hour => REALTIME_SECS,
            MetricsRange::Day => 300,
            MetricsRange::Week => 1800,
            MetricsRange::Month => MONTH_SECS,
        };
        let realtime = interval == REALTIME_SECS;
        let ids = [
            c.cpu,
            c.memory,
            c.net_in,
            c.net_out,
            c.disk_read,
            c.disk_write,
        ];
        let perf = self
            .soap_perf(
                vm,
                &[Query {
                    counters: &ids,
                    interval,
                    // By count: the clocks of vCenter and this server may differ.
                    since: (!realtime).then(|| Utc::now() - range.duration()),
                    max_samples: realtime.then_some(3600 / REALTIME_SECS),
                }],
            )
            .await?;
        let samples = perf.first().map_or_else(Vec::new, |(_, p)| {
            p.times
                .iter()
                .enumerate()
                .map(|(i, at)| {
                    // Percentages come in hundredths.
                    let percent = |id| p.at(id, i).map(|v| (v / 100.0).clamp(0.0, 100.0));
                    let rate = |id| p.at(id, i).map(|v| v * KIB);
                    MetricSample {
                        at: Some(*at),
                        cpu_percent: percent(c.cpu),
                        memory_used_mb: percent(c.memory)
                            .zip(total_mb)
                            .map(|(pct, total)| total * pct / 100.0),
                        memory_total_mb: total_mb,
                        disk_read_bps: rate(c.disk_read),
                        disk_write_bps: rate(c.disk_write),
                        net_in_bps: rate(c.net_in),
                        net_out_bps: rate(c.net_out),
                    }
                })
                .collect()
        });
        Ok(MetricsHistory {
            range,
            step_secs: interval,
            samples,
        })
    }

    /// Estimated from the average rate of every two hours since the start of
    /// the calendar month (UTC): vCenter keeps no traffic counter.
    pub(super) async fn soap_bandwidth(
        &self,
        vm: &str,
    ) -> Result<BandwidthUsage, IntegrationError> {
        let c = self.soap_counters().await?;
        let since = month_start(Utc::now());
        let perf = self
            .soap_perf(
                vm,
                &[Query {
                    counters: &[c.net_total],
                    interval: MONTH_SECS,
                    since: Some(since),
                    max_samples: None,
                }],
            )
            .await?;
        Ok(BandwidthUsage {
            counted_gb: perf
                .first()
                .map_or(0.0, |(_, p)| traffic_gb(p, c.net_total)),
            estimated: true,
            period_start: Some(since),
            ..BandwidthUsage::default()
        })
    }
}

fn month_start(now: DateTime<Utc>) -> DateTime<Utc> {
    Utc.with_ymd_and_hms(now.year(), now.month(), 1, 0, 0, 0)
        .single()
        .unwrap_or(now)
}

fn traffic_gb(p: &Perf, counter: Option<u32>) -> f64 {
    let kib: f64 = (0..p.times.len()).filter_map(|i| p.at(counter, i)).sum();
    // An empty float sum is -0.0, which would be shown as "-0.00".
    crate::util::bytes_to_gib_f64((kib + 0.0) * KIB * f64::from(MONTH_SECS))
}

/// Value of a property in a `RetrieveProperties` answer.
fn property<'a>(root: &'a El, name: &str) -> Option<&'a El> {
    root.all("propSet")
        .into_iter()
        .find(|p| p.text_at(&["name"]) == Some(name))
        .and_then(|p| p.children("val").next())
}

fn number(s: &str) -> Option<f64> {
    s.trim().parse().ok()
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Minimal element tree (local names; attributes are not needed).
#[derive(Debug, Default)]
struct El {
    name: String,
    text: String,
    kids: Vec<El>,
}

impl El {
    fn parse(xml: &str) -> Result<Self, IntegrationError> {
        let bad = |e: &dyn std::fmt::Display| {
            IntegrationError::Transport(format!("unexpected answer from vCenter: {e}"))
        };
        let mut reader = quick_xml::Reader::from_str(xml);
        let mut stack = vec![El::default()];
        loop {
            match reader.read_event().map_err(|e| bad(&e))? {
                Event::Start(e) => stack.push(El {
                    name: AsRef::<str>::as_ref(&e.local_name()).to_owned(),
                    ..El::default()
                }),
                Event::Empty(e) => {
                    let el = El {
                        name: AsRef::<str>::as_ref(&e.local_name()).to_owned(),
                        ..El::default()
                    };
                    if let Some(parent) = stack.last_mut() {
                        parent.kids.push(el);
                    }
                }
                Event::End(_) => {
                    let done = stack.pop();
                    match (stack.last_mut(), done) {
                        (Some(parent), Some(el)) => parent.kids.push(el),
                        _ => return Err(bad(&"unbalanced XML")),
                    }
                }
                Event::Text(t) => {
                    if let Some(el) = stack.last_mut() {
                        el.text.push_str(&t);
                    }
                }
                Event::Eof => break,
                _ => {}
            }
        }
        match (stack.pop(), stack.is_empty()) {
            (Some(root), true) => Ok(root),
            _ => Err(bad(&"truncated XML")),
        }
    }

    fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a El> {
        self.kids.iter().filter(move |k| k.name == name)
    }

    /// Text of the element at `path` below this one.
    fn text_at(&self, path: &[&str]) -> Option<&str> {
        let mut el = self;
        for name in path {
            el = el.kids.iter().find(|k| k.name == *name)?;
        }
        Some(el.text.trim())
    }

    /// Every descendant called `name`, not looking inside a match.
    fn all(&self, name: &str) -> Vec<&El> {
        let mut out = Vec::new();
        for k in &self.kids {
            if k.name == name {
                out.push(k);
            } else {
                out.extend(k.all(name));
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn no_samples_is_a_positive_zero() {
        let gb = traffic_gb(&Perf::default(), Some(1));
        assert_eq!(format!("{gb:.2}"), "0.00");
    }
}
