//! WinDivert traffic monitor + on-demand token-bucket shaper.
//!
//! Two network-layer handles with distinct roles:
//!   * `sniff` (SNIFF | RECV_ONLY, always open): receives *copies* of packets
//!     so the originals keep flowing in the kernel untouched. Used only for
//!     process attribution and byte/rate counting. Adds no latency.
//!   * `shaper` (divert mode, opened ONLY while a limiting rule is active):
//!     captures packets, and either re-injects immediately, drops, or queues
//!     them in a per-(exe, direction) token bucket. A drainer re-injects
//!     queued packets as tokens refill.
//!
//! Only one *diverting* handle is ever open. A second diverting handle would
//! re-capture our own re-injected packets and silently drop them (断网); the
//! sniff handle cannot do that because it never diverts.

use std::collections::VecDeque;
use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use windivert_sys::{WinDivertFlags, WinDivertParam};

use super::{OTHER_EXE, Shared, synthetic};
use super::divert::{DivertHandle, Packet};

/// Receive buffer size. WinDivert never hands us anything larger than a single
/// (possibly offloaded) IP packet; 64 KiB covers the maximum.
const RECV_BUFFER: usize = 65_535;
/// How often the drainer wakes to refill buckets and flush queues.
const DRAIN_INTERVAL: Duration = Duration::from_millis(5);
/// Queue sizing. The buffer must hold roughly one rate-window worth of
/// traffic, otherwise bursty arrivals overflow it and tail-drops make TCP
/// slash its congestion window — throughput then settles far *below* the
/// configured limit (e.g. a 25 MB/s limit yielding only 10 MB/s).
/// A fixed 1 MB / 256-packet cap gives just ~15 ms at 25 MB/s, which is why
/// it has to scale with the rate.
const QUEUE_TIME_MILLIS: u64 = 250;
const MIN_QUEUE_BYTES: u64 = 64 * 1024;
const MAX_QUEUE_BYTES: u64 = 16 * 1024 * 1024;

/// Return `(max packets, max bytes)` for a bucket refilling at `rate` B/s.
fn queue_limits(rate: u64) -> (usize, usize) {
    let bytes = (rate.saturating_mul(QUEUE_TIME_MILLIS) / 1000)
        .max(MIN_QUEUE_BYTES)
        .min(MAX_QUEUE_BYTES) as usize;
    // Assume ~1 KiB per packet for the count cap; the byte cap is the real
    // limiter for full-size packets, this only guards against tiny-packet floods.
    let pkts = (bytes / 1024).max(64);
    (pkts, bytes)
}
/// Sniff handle filter: every non-loopback packet, including packets the
/// shaper re-injected. Those carry the `impostor` flag, and while the shaper is
/// open the sniff handle sees ONLY that re-injected copy (the original was
/// diverted by the higher-priority shaper). Excluding impostor here would make
/// the process rate table read zero whenever a limit is active. No packet is
/// counted twice: it is either seen as an original or as a re-injection.
const SNIFF_FILTER: &str = "!loopback";
/// Build the shaper filter for the directions that actually need shaping.
/// Restricting by direction is critical: while only download is limited, a
/// wide `!loopback` filter still diverts every upload ACK through userland.
/// At high throughput that round-trip delays ACKs and TCP collapses to a
/// fraction of the configured limit (50 MB/s link, 25 MB/s limit → 10 MB/s).
/// `!impostor` stops us re-capturing packets this handle re-injected.
pub fn shaper_filter(want_down: bool, want_up: bool) -> String {
    let dir = match (want_down, want_up) {
        (true, true) => "",
        (true, false) => "inbound and ",
        (false, true) => "outbound and ",
        (false, false) => "inbound and ", // never opened in this state
    };
    format!("{dir}!loopback and !impostor and (tcp or udp)")
}
/// Sniff runs below the shaper so it observes copies without ever blocking.
const SNIFF_PRIORITY: i16 = -100;
/// The diverting shaper runs at high priority.
const SHAPER_PRIORITY: i16 = 100;

/// Open the always-on sniff handle. Fails if not elevated or the driver /
/// DLLs are missing. Packets are copied, never diverted, so this is latency-free.
pub fn open_sniff() -> Result<DivertHandle, io::Error> {
    let handle = DivertHandle::network(
        SNIFF_FILTER,
        SNIFF_PRIORITY,
        WinDivertFlags::new().set_sniff().set_recv_only(),
    )?;
    handle.set_param(WinDivertParam::QueueLength, 8192);
    handle.set_param(WinDivertParam::QueueSize, 8 * 1024 * 1024);
    Ok(handle)
}

/// Open the on-demand diverting shaper handle for the given directions.
pub fn open_shaper(want_down: bool, want_up: bool) -> Result<DivertHandle, io::Error> {
    let handle = DivertHandle::network(
        &shaper_filter(want_down, want_up),
        SHAPER_PRIORITY,
        WinDivertFlags::new(),
    )?;
    handle.set_param(WinDivertParam::QueueLength, 8192);
    handle.set_param(WinDivertParam::QueueSize, 16 * 1024 * 1024);
    handle.set_param(WinDivertParam::QueueTime, 2000);
    Ok(handle)
}

/// Traffic direction, from the local host's point of view.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub enum Dir {
    /// Inbound / download.
    Down,
    /// Outbound / upload.
    Up,
}

/// Bucket identity: one token bucket per executable per direction.
pub type BucketKey = (String, Dir);

/// A token bucket plus the queue of packets waiting on it.
pub struct ShapedBucket {
    pub tb: TokenBucket,
    pub queue: VecDeque<Packet>,
    pub queued_bytes: usize,
    /// Recomputed whenever the rate changes so a lowered limit still shrinks
    /// the buffer (and a raised one can grow it).
    max_pkts: usize,
    max_bytes: usize,
}

impl ShapedBucket {
    pub fn new(rate: u64) -> Self {
        let (max_pkts, max_bytes) = queue_limits(rate);
        Self {
            tb: TokenBucket::new(rate),
            queue: VecDeque::new(),
            queued_bytes: 0,
            max_pkts,
            max_bytes,
        }
    }

    pub fn set_rate(&mut self, rate: u64) {
        self.tb.set_rate(rate);
        let (max_pkts, max_bytes) = queue_limits(rate);
        self.max_pkts = max_pkts;
        self.max_bytes = max_bytes;
    }

    fn queue_has_room(&self, len: usize) -> bool {
        self.queue.len() < self.max_pkts && self.queued_bytes + len <= self.max_bytes
    }
}

/// A byte-denominated token bucket. Capacity equals 200 ms' worth of traffic
/// (floored at 8 KiB), giving a short burst so a new limit settles quickly.
#[derive(Debug)]
pub struct TokenBucket {
    rate: u64,
    capacity: f64,
    tokens: f64,
    last: Instant,
}

const BURST_MILLIS: u64 = 200;
const MIN_CAPACITY: u64 = 8 * 1024;

fn capacity_for(rate: u64) -> f64 {
    (rate.saturating_mul(BURST_MILLIS) / 1000).max(MIN_CAPACITY) as f64
}

impl TokenBucket {
    pub fn new(rate: u64) -> Self {
        Self::new_at(rate, Instant::now())
    }

    /// Construct with an explicit start instant (used by tests for determinism).
    pub fn new_at(rate: u64, now: Instant) -> Self {
        Self::with_capacity(rate, capacity_for(rate), now)
    }

    /// Construct with an explicit capacity (used by tests for determinism).
    pub fn with_capacity(rate: u64, capacity: f64, now: Instant) -> Self {
        Self {
            rate,
            capacity,
            tokens: capacity,
            last: now,
        }
    }

    /// Update the fill rate (e.g. after a rule edit), resizing the capacity
    /// and clamping current tokens to it.
    pub fn set_rate(&mut self, rate: u64) {
        if rate != self.rate {
            self.rate = rate;
            self.capacity = capacity_for(rate);
            if self.tokens > self.capacity {
                self.tokens = self.capacity;
            }
        }
    }

    /// Add tokens for elapsed time since the last refill, capped at capacity.
    pub fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        if dt > 0.0 {
            self.tokens = (self.tokens + dt * self.rate as f64).min(self.capacity);
            self.last = now;
        }
    }

    /// Try to spend `n` bytes' worth of tokens. Returns `true` if consumed.
    pub fn try_take(&mut self, n: u64) -> bool {
        let n = n as f64;
        if n > self.capacity {
            if self.tokens >= self.capacity {
                self.tokens = 0.0;
                true
            } else {
                false
            }
        } else if self.tokens >= n {
            self.tokens -= n;
            true
        } else {
            false
        }
    }
}

/// Rolling diagnostics for the sniff loop, reported every 5 seconds.
#[derive(Default)]
struct SniffStats {
    packets: u64,
    attributed: u64,
}

/// Sniff thread: read-only copies for attribution + rate accounting.
/// Packets are never re-injected here (the kernel never diverted them).
pub(crate) fn run_sniffer(shared: Arc<Shared>, handle: Arc<DivertHandle>) {
    tracing::info!("sniffer thread started");
    let mut buf = vec![0u8; RECV_BUFFER];
    let mut stats = SniffStats::default();
    let mut last_report = Instant::now();

    while shared.running.load(Ordering::Relaxed) && handle.alive() {
        let (len, addr) = match handle.recv(&mut buf) {
            Ok(v) => v,
            Err(e) => {
                if !handle.alive() {
                    break;
                }
                tracing::warn!("sniffer: recv error: {e}");
                continue;
            }
        };
        stats.packets += 1;
        shared.diag.packets_recv.fetch_add(1, Ordering::Relaxed);

        let outbound = addr.outbound();
        let parsed = parse_packet(&buf[..len]);
        let exe = match parsed {
            Some((proto, src, dst)) => {
                let (local, remote) = if outbound { (src, dst) } else { (dst, src) };
                shared.flows.lock().unwrap().exe_for(proto, local, remote)
            }
            None => None,
        };
        if exe.is_some() {
            stats.attributed += 1;
            shared.diag.attributed.fetch_add(1, Ordering::Relaxed);
        }

        let (down, up) = if outbound { (0, len as u64) } else { (len as u64, 0) };
        let mut flows = shared.flows.lock().unwrap();
        match exe {
            Some(exe) => flows.add_bytes(&exe, down, up),
            None => flows.add_unattributed(down, up),
        }
        drop(flows);

        if last_report.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                "sniffer 5s: packets={} attributed={}",
                stats.packets, stats.attributed
            );
            stats = SniffStats::default();
            last_report = Instant::now();
        }
    }
    tracing::info!("sniffer thread exiting");
}

/// Rolling diagnostics for the shaper loop, reported every 5 seconds.
#[derive(Default)]
struct EngineStats {
    recv_ok: u64,
    recv_err: u64,
    sent: u64,
    send_err: u64,
    calc_err: u64,
    queued: u64,
    dropped: u64,
}

/// Shaper thread entry point: capture, classify, verdict, re-inject.
pub(crate) fn run_engine(shared: Arc<Shared>, handle: Arc<DivertHandle>) {
    tracing::info!("engine thread started");
    let mut buf = vec![0u8; RECV_BUFFER];
    let mut stats = EngineStats::default();
    let mut last_report = Instant::now();

    while shared.running.load(Ordering::Relaxed) && handle.alive() {
        let (len, addr) = match handle.recv(&mut buf) {
            Ok(v) => v,
            Err(e) => {
                if !handle.alive() {
                    break;
                }
                stats.recv_err += 1;
                tracing::warn!("engine: recv error: {e}");
                continue;
            }
        };
        stats.recv_ok += 1;
        // Own the packet and recalculate checksums before any re-injection.
        // Captured packets can carry incomplete checksums due to hardware
        // offload; re-injecting them unmodified makes WinDivertSend report
        // success while the packets are dropped downstream.
        let mut packet = Packet {
            addr,
            data: buf[..len].to_vec(),
        };
        if DivertHandle::recalculate_checksums(&mut packet).is_err() {
            stats.calc_err += 1;
        }
        handle_packet(&handle, &shared, packet, &mut stats);

        if last_report.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                "engine 5s: recv_ok={} recv_err={} sent={} send_err={} calc_err={} queued={} dropped={}",
                stats.recv_ok, stats.recv_err, stats.sent, stats.send_err,
                stats.calc_err, stats.queued, stats.dropped
            );
            stats = EngineStats::default();
            last_report = Instant::now();
        }
    }
    tracing::info!("engine thread exiting");
}

/// Classify one captured packet and apply a shaping verdict.
fn handle_packet(
    divert: &DivertHandle,
    shared: &Shared,
    packet: Packet,
    stats: &mut EngineStats,
) {
    let outbound = packet.outbound();

    // Attribute the packet to a process via the flow table. The sniff thread
    // also maintains this table; both take the lock independently.
    let parsed = parse_packet(&packet.data);
    let exe = match parsed {
        Some((proto, src, dst)) => {
            let (local, remote) = if outbound { (src, dst) } else { (dst, src) };
            shared.flows.lock().unwrap().exe_for(proto, local, remote)
        }
        None => None,
    };

    // Master switch off: the supervisor should have closed this handle in this
    // state, but keep a defensive pass-through in case of a race.
    if !shared.master.load(Ordering::Relaxed) {
        send_packet(divert, shared, &packet, stats);
        return;
    }

    // Look up the rule (cloned so we don't hold the rules lock). The "Unknown"
    // row is never shaped; a disabled rule counts as no rule here.
    let rule = exe
        .as_ref()
        .filter(|e| synthetic::is_shapable(e))
        .and_then(|e| shared.rules.lock().unwrap().get(e).cloned())
        .filter(|r| !r.disabled);

    match rule {
        // No process match, or no rule: apply the "other traffic" fallback.
        None => {
            let other = *shared.other.lock().unwrap();
            let limit = if outbound { other.up_bps } else { other.down_bps };
            match limit {
                None => send_packet(divert, shared, &packet, stats),
                Some(0) => {
                    shared.diag.dropped.fetch_add(1, Ordering::Relaxed);
                    stats.dropped += 1;
                }
                Some(rate) => shape(divert, shared, packet, OTHER_EXE, rate, outbound, stats),
            }
        }
        // Blocked: drop everything for this process.
        Some(r) if r.blocked => {
            shared.diag.dropped.fetch_add(1, Ordering::Relaxed);
            stats.dropped += 1;
        }
        Some(r) => {
            let limit = if outbound { r.up_limit } else { r.down_limit };
            match limit {
                None => send_packet(divert, shared, &packet, stats),
                Some(0) => {
                    shared.diag.dropped.fetch_add(1, Ordering::Relaxed);
                    stats.dropped += 1;
                }
                Some(rate) => {
                    let exe = exe.expect("rule implies a resolved exe path");
                    shape(divert, shared, packet, &exe, rate, outbound, stats)
                }
            }
        }
    }
}

/// Queue or release a packet against the bucket for `key` at `rate`.
fn shape(
    divert: &DivertHandle,
    shared: &Shared,
    packet: Packet,
    key: &str,
    rate: u64,
    outbound: bool,
    stats: &mut EngineStats,
) {
    let len = packet.data.len();
    let dir = if outbound { Dir::Up } else { Dir::Down };
    let mut buckets = shared.buckets.lock().unwrap();
    let bucket = buckets
        .entry((key.to_string(), dir))
        .or_insert_with(|| ShapedBucket::new(rate));
    bucket.set_rate(rate);
    bucket.tb.refill(Instant::now());

    if bucket.tb.try_take(len as u64) {
        drop(buckets);
        send_packet(divert, shared, &packet, stats);
    } else if bucket.queue_has_room(len) {
        bucket.queued_bytes += len;
        bucket.queue.push_back(packet);
        stats.queued += 1;
    } else {
        shared.diag.dropped.fetch_add(1, Ordering::Relaxed);
        stats.dropped += 1;
    }
}

/// Re-inject every packet still held in shaping buckets. Called before the
/// shaper handle is closed so that packets already diverted out of the kernel
/// are never lost (which would stall the affected TCP connections).
pub(crate) fn flush_buckets(handle: &DivertHandle, shared: &Shared) {
    let mut buckets = shared.buckets.lock().unwrap();
    for bucket in buckets.values_mut() {
        for pkt in bucket.queue.drain(..) {
            let _ = handle.send(&pkt.addr, &pkt.data);
        }
        bucket.queued_bytes = 0;
    }
    buckets.clear();
}

/// Re-inject one packet through the shaper handle. Byte accounting is done by
/// the sniff handle, so nothing is counted here.
fn send_packet(
    divert: &DivertHandle,
    shared: &Shared,
    packet: &Packet,
    stats: &mut EngineStats,
) {
    if let Err(e) = divert.send(&packet.addr, &packet.data) {
        stats.send_err += 1;
        if stats.send_err <= 5 || stats.send_err.is_multiple_of(500) {
            tracing::warn!(
                "engine: send failed (#{}) len={}: {e}",
                stats.send_err,
                packet.data.len()
            );
        }
        return;
    }
    stats.sent += 1;
    shared.diag.shaped.fetch_add(1, Ordering::Relaxed);
}

/// Drainer thread entry point: flush queued packets as tokens refill.
pub(crate) fn run_drainer(shared: Arc<Shared>, handle: Arc<DivertHandle>) {
    tracing::info!("drainer thread started");
    while shared.running.load(Ordering::Relaxed) && handle.alive() {
        let now = Instant::now();
        let mut to_send: Vec<Packet> = Vec::new();
        {
            let mut buckets = shared.buckets.lock().unwrap();
            for bucket in buckets.values_mut() {
                bucket.tb.refill(now);
                while let Some(front) = bucket.queue.front() {
                    let plen = front.data.len();
                    if bucket.tb.try_take(plen as u64) {
                        let pkt = bucket.queue.pop_front().unwrap();
                        bucket.queued_bytes = bucket.queued_bytes.saturating_sub(plen);
                        to_send.push(pkt);
                    } else {
                        break;
                    }
                }
            }
        }
        for pkt in &to_send {
            if handle.send(&pkt.addr, &pkt.data).is_ok() {
                shared.diag.shaped.fetch_add(1, Ordering::Relaxed);
            } else {
                tracing::warn!("drainer: send failed");
            }
        }
        std::thread::sleep(DRAIN_INTERVAL);
    }
    tracing::info!("drainer thread exiting");
}

/// Zero-copy parse of an IPv4/IPv6 packet into `(protocol, src, dst)` socket
/// addresses. Ports are extracted for TCP/UDP; other protocols yield port 0.
fn parse_packet(data: &[u8]) -> Option<(u8, SocketAddr, SocketAddr)> {
    let version = data.first()? >> 4;
    match version {
        4 => {
            if data.len() < 20 {
                return None;
            }
            let ihl = (data[0] & 0x0f) as usize * 4;
            if ihl < 20 || data.len() < ihl {
                return None;
            }
            let proto = data[9];
            let src_ip = Ipv4Addr::new(data[12], data[13], data[14], data[15]);
            let dst_ip = Ipv4Addr::new(data[16], data[17], data[18], data[19]);
            let (sp, dp) = l4_ports(proto, &data[ihl..]);
            Some((
                proto,
                SocketAddr::new(IpAddr::V4(src_ip), sp),
                SocketAddr::new(IpAddr::V4(dst_ip), dp),
            ))
        }
        6 => {
            if data.len() < 40 {
                return None;
            }
            let proto = data[6];
            let src_ip = Ipv6Addr::from(<[u8; 16]>::try_from(&data[8..24]).ok()?);
            let dst_ip = Ipv6Addr::from(<[u8; 16]>::try_from(&data[24..40]).ok()?);
            let (sp, dp) = l4_ports(proto, &data[40..]);
            Some((
                proto,
                SocketAddr::new(IpAddr::V6(src_ip), sp),
                SocketAddr::new(IpAddr::V6(dst_ip), dp),
            ))
        }
        _ => None,
    }
}

/// Extract `(src_port, dst_port)` for TCP (6) / UDP (17); `(0, 0)` otherwise.
fn l4_ports(proto: u8, l4: &[u8]) -> (u16, u16) {
    if (proto == 6 || proto == 17) && l4.len() >= 4 {
        (
            u16::from_be_bytes([l4[0], l4[1]]),
            u16::from_be_bytes([l4[2], l4[3]]),
        )
    } else {
        (0, 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_bucket_allows_burst_up_to_capacity() {
        let t0 = Instant::now();
        let mut b = TokenBucket::with_capacity(1000, 1000.0, t0);
        assert!(b.try_take(1000));
        assert!(!b.try_take(1));
    }

    #[test]
    fn refill_is_proportional_to_elapsed_time() {
        let t0 = Instant::now();
        let mut b = TokenBucket::with_capacity(1000, 1000.0, t0);
        assert!(b.try_take(1000));
        b.refill(t0 + Duration::from_millis(500));
        assert!(b.try_take(500));
        assert!(!b.try_take(1));
    }

    #[test]
    fn refill_never_exceeds_capacity() {
        let t0 = Instant::now();
        let mut b = TokenBucket::with_capacity(1000, 1000.0, t0);
        assert!(b.try_take(1000));
        b.refill(t0 + Duration::from_secs(10));
        assert!(b.try_take(1000));
        assert!(!b.try_take(1));
    }

    #[test]
    fn oversized_packet_passes_only_when_full() {
        let t0 = Instant::now();
        let mut b = TokenBucket::with_capacity(500, 500.0, t0);
        assert!(b.try_take(1500));
        assert!(!b.try_take(1500));
        b.refill(t0 + Duration::from_secs(1));
        assert!(b.try_take(1500));
    }

    #[test]
    fn set_rate_clamps_tokens_to_new_capacity() {
        let t0 = Instant::now();
        let mut b = TokenBucket::with_capacity(1_000_000, 1_000_000.0, t0);
        b.set_rate(400_000);
        assert!(b.try_take(80_000));
        assert!(!b.try_take(1));
    }

    #[test]
    fn shaper_filter_only_captures_limited_directions() {
        // A download-only limit must not divert upload ACKs; otherwise the
        // userland round-trip delays ACKs and TCP throughput collapses.
        let down = shaper_filter(true, false);
        assert!(down.contains("inbound"));
        assert!(!down.contains("outbound"));

        let up = shaper_filter(false, true);
        assert!(up.contains("outbound"));
        assert!(!up.contains("inbound"));

        let both = shaper_filter(true, true);
        assert!(!both.contains("inbound"));
        assert!(!both.contains("outbound"));
        assert!(both.contains("!impostor"));
    }

    #[test]
    fn queue_buffer_scales_with_rate() {
        // At 25 MB/s a 250 ms buffer is ~6.25 MB — well above the old fixed
        // 1 MB that caused TCP to back off to a fraction of the limit.
        let (pkts25, bytes25) = queue_limits(25 * 1024 * 1024);
        assert_eq!(bytes25, 25 * 1024 * 1024 / 4);
        assert!(pkts25 * 1024 >= bytes25);

        // Slow limits still get a usable minimum; huge ones are capped.
        assert_eq!(queue_limits(0).1, MIN_QUEUE_BYTES as usize);
        assert_eq!(queue_limits(u64::MAX).1, MAX_QUEUE_BYTES as usize);
    }

    #[test]
    fn bucket_queue_limits_follow_rate_changes() {
        let mut b = ShapedBucket::new(1024 * 1024);
        let small = (b.max_pkts, b.max_bytes);
        b.set_rate(50 * 1024 * 1024);
        assert!(b.max_bytes > small.1);
    }

    #[test]
    fn burst_capacity_is_short() {
        assert_eq!(capacity_for(1_000_000), 200_000.0);
        assert_eq!(capacity_for(1000), MIN_CAPACITY as f64);
        assert_eq!(capacity_for(0), MIN_CAPACITY as f64);
    }

    #[test]
    fn parses_ipv4_tcp_5tuple() {
        let mut pkt = vec![0u8; 24];
        pkt[0] = 0x45;
        pkt[9] = 6;
        pkt[12..16].copy_from_slice(&[10, 0, 0, 1]);
        pkt[16..20].copy_from_slice(&[93, 184, 216, 34]);
        pkt[20..22].copy_from_slice(&50000u16.to_be_bytes());
        pkt[22..24].copy_from_slice(&443u16.to_be_bytes());

        let (proto, src, dst) = parse_packet(&pkt).unwrap();
        assert_eq!(proto, 6);
        assert_eq!(src, "10.0.0.1:50000".parse().unwrap());
        assert_eq!(dst, "93.184.216.34:443".parse().unwrap());
    }

    #[test]
    fn rejects_truncated_and_non_ip() {
        assert!(parse_packet(&[]).is_none());
        assert!(parse_packet(&[0x45, 0x00]).is_none());
        assert!(parse_packet(&[0x00; 20]).is_none());
    }
}
