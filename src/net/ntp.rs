//! NTP (SNTP) で時計のずれを測り、画面の「今」を合わせる。
//!
//! なるべく軽くするため、非同期ランタイムは使わない。
//! - オンの間だけ、スレッドを 1 本置く。ほとんどの時間は `recv_timeout` で眠っている。
//!   オフにしたら送り口を捨てて、スレッドを終わらせる
//! - 1 回の同期で、UDP の 48 バイトの要求を最大 `SAMPLES` 回送る。往復が一番短かった応答を使う
//! - 合わせたら `SYNC_INTERVAL` ごとに合わせ直す。失敗したら `RETRY_MIN` から倍々に間をあける
//! - `CHECK_INTERVAL` ごとに、パソコンの時計と経過時間 (`Instant`) を比べる。OS が時計を
//!   合わせ直した・スリープから戻ったなどで食い違ったら、すぐ合わせ直す
//!
//! パソコンの時計そのものは変えない。ずれは `crate::clock` に入れ、`clock::now()` が足す。

use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::net::{IpAddr, Ipv6Addr, SocketAddr, ToSocketAddrs, UdpSocket};
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Utc};

use crate::clock;
use crate::config::NtpConfig;

pub const DEFAULT_PORT: u16 = 123;

/// 1 回の要求の待ち時間
const TIMEOUT: Duration = Duration::from_secs(2);
/// 1 回の同期で送る要求の数と、その間隔
const SAMPLES: usize = 3;
const SAMPLE_GAP: Duration = Duration::from_secs(2);
/// これより往復に時間のかかった応答は使わない
const MAX_DELAY: Duration = Duration::from_millis(1500);
/// 合わせられたあと、次に合わせ直すまで
const SYNC_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// 失敗したあとの待ち時間 (倍々に増やす)
const RETRY_MIN: Duration = Duration::from_secs(30);
const RETRY_MAX: Duration = Duration::from_secs(30 * 60);
/// 時計が飛んでいないかを見る間隔と、合わせ直す食い違いの大きさ
const CHECK_INTERVAL: Duration = Duration::from_secs(60);
const JUMP_THRESHOLD_MS: i64 = 500;
/// 「今すぐ同期」を続けて押されても、この間は送らない
const MANUAL_GAP: Duration = Duration::from_secs(15);

/// 1900-01-01 から 1970-01-01 までの秒数
const NTP_UNIX_OFFSET: i64 = 2_208_988_800;

/// 最後に合わせられた結果。
#[derive(Clone, Debug, PartialEq)]
pub struct Synced {
    /// 合わせた時刻 (合わせたあとの時計で)
    pub at: DateTime<Utc>,
    /// パソコンの時計に足す量
    pub offset: chrono::Duration,
    /// 往復にかかった時間
    pub delay: chrono::Duration,
    /// 応答したサーバーのアドレス
    pub addr: SocketAddr,
}

/// 設定画面に出す状態。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct NtpStatus {
    /// いま問い合わせている
    pub syncing: bool,
    /// 最後に合わせられた結果 (サーバーを変えても、次に合わせるまで残す)
    pub last: Option<Synced>,
    /// 最後の問い合わせが失敗していたら、その理由
    pub error: Option<String>,
}

/// スレッドと共有するもの。`generation` が変わったら、古いスレッドの結果は捨てる。
#[derive(Default)]
struct Shared {
    generation: u64,
    status: NtpStatus,
}

enum Command {
    SyncNow,
}

/// NTP の同期係。設定に合わせてスレッドを起こす・止める。
pub struct NtpClient {
    shared: Arc<Mutex<Shared>>,
    worker: Option<Sender<Command>>,
    config: NtpConfig,
}

impl NtpClient {
    pub fn start(config: &NtpConfig) -> Self {
        let mut c = Self {
            shared: Arc::default(),
            worker: None,
            config: config.clone(),
        };
        if config.enabled {
            c.spawn();
        }
        c
    }

    /// 設定が変わっていたら、スレッドを起こし直す。
    /// オフにしたら、ずれを消してパソコンの時計に戻す。サーバーを変えただけなら、
    /// 新しいサーバーで合わせられるまで今のずれを使い続ける。
    pub fn apply(&mut self, config: &NtpConfig) {
        if *config == self.config {
            return;
        }
        self.config = config.clone();
        self.stop(!config.enabled);
        if config.enabled {
            self.spawn();
        }
    }

    /// 「今すぐ同期」。短い間に何度も頼まれたら、スレッドの側で間引く。
    pub fn sync_now(&self) {
        if let Some(tx) = &self.worker {
            let _ = tx.send(Command::SyncNow);
        }
    }

    pub fn enabled(&self) -> bool {
        self.worker.is_some()
    }

    pub fn status(&self) -> NtpStatus {
        lock(&self.shared).status.clone()
    }

    /// スレッドを止める。`clear` なら、ずれと状態も消す。
    fn stop(&mut self, clear: bool) {
        // 送り口を捨てると、スレッドは次に起きたときに終わる
        self.worker = None;
        let mut s = lock(&self.shared);
        // 古いスレッドが問い合わせ中でも、その結果は使わない
        s.generation += 1;
        s.status.syncing = false;
        s.status.error = None;
        if clear {
            s.status = NtpStatus::default();
            clock::clear_offset();
        }
    }

    fn spawn(&mut self) {
        let (tx, rx) = mpsc::channel();
        let generation = lock(&self.shared).generation;
        let worker = Worker {
            server: self.config.server.clone(),
            shared: self.shared.clone(),
            generation,
        };
        let spawned = std::thread::Builder::new()
            .name("ntp".into())
            .spawn(move || worker.run(rx));
        match spawned {
            Ok(_) => self.worker = Some(tx),
            Err(e) => tracing::warn!("NTP のスレッドを起こせない: {e}"),
        }
    }
}

fn lock(m: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

struct Worker {
    server: String,
    shared: Arc<Mutex<Shared>>,
    generation: u64,
}

impl Worker {
    fn run(self, rx: mpsc::Receiver<Command>) {
        let mut next_sync = Instant::now();
        let mut retry = RETRY_MIN;
        let mut last_attempt: Option<Instant> = None;
        // 合わせたときの (経過時間, パソコンの時計)。時計が飛んだかを見る
        let mut base: Option<(Instant, DateTime<Utc>)> = None;
        loop {
            let now = Instant::now();
            if now >= next_sync {
                last_attempt = Some(now);
                if !self.set_syncing() {
                    return;
                }
                match sync(&self.server) {
                    Ok(s) => {
                        if !self.apply_ok(&s) {
                            return;
                        }
                        base = Some((Instant::now(), Utc::now()));
                        retry = RETRY_MIN;
                        next_sync = Instant::now() + SYNC_INTERVAL;
                    }
                    Err(why) => {
                        if !self.apply_err(why) {
                            return;
                        }
                        next_sync = Instant::now() + retry;
                        retry = (retry * 2).min(RETRY_MAX);
                    }
                }
                continue;
            }
            let wait = next_sync.saturating_duration_since(now).min(CHECK_INTERVAL);
            match rx.recv_timeout(wait) {
                // 前の問い合わせから間がなければ、間があくまで待ってから合わせる
                Ok(Command::SyncNow) => {
                    let earliest = last_attempt.map_or(Instant::now(), |t| t + MANUAL_GAP);
                    next_sync = next_sync.min(earliest);
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some((mono, wall)) = base
                        && clock_jumped(mono, wall, Instant::now(), Utc::now())
                    {
                        tracing::info!("時計が飛んだので、時刻を合わせ直す");
                        base = None;
                        next_sync = Instant::now();
                    }
                }
                Err(RecvTimeoutError::Disconnected) => return,
            }
        }
    }

    /// 共有の状態を書き換える。止められていたら (世代が違えば) 何もせず `false`。
    fn update(&self, f: impl FnOnce(&mut NtpStatus)) -> bool {
        let mut s = lock(&self.shared);
        if s.generation != self.generation {
            return false;
        }
        f(&mut s.status);
        true
    }

    fn set_syncing(&self) -> bool {
        self.update(|s| s.syncing = true)
    }

    fn apply_ok(&self, sample: &Sample) -> bool {
        let offset = chrono::Duration::nanoseconds(sample.offset_ns as i64);
        let delay = chrono::Duration::nanoseconds(sample.delay_ns as i64);
        let server = &self.server;
        tracing::info!(
            "NTP: {server} ({}) ずれ {:+.3} 秒, 往復 {:.3} 秒",
            sample.addr,
            sample.offset_ns as f64 / 1e9,
            sample.delay_ns as f64 / 1e9
        );
        // ずれを入れるのも、止められていないことを確かめたロックの中で行う
        self.update(|s| {
            clock::set_offset(offset);
            s.syncing = false;
            s.error = None;
            s.last = Some(Synced {
                at: clock::now(),
                offset,
                delay,
                addr: sample.addr,
            });
        })
    }

    fn apply_err(&self, why: String) -> bool {
        let server = &self.server;
        self.update(|s| {
            if s.error.is_none() {
                tracing::warn!("NTP: {server} と同期できない: {why}");
            } else {
                tracing::debug!("NTP: {server} と同期できない: {why}");
            }
            s.syncing = false;
            s.error = Some(why);
        })
    }
}

/// 合わせたときから、パソコンの時計と経過時間が `JUMP_THRESHOLD_MS` より食い違ったか。
fn clock_jumped(
    base_mono: Instant,
    base_wall: DateTime<Utc>,
    mono: Instant,
    wall: DateTime<Utc>,
) -> bool {
    let wall_ms = (wall - base_wall).num_milliseconds();
    let mono_ms = mono.saturating_duration_since(base_mono).as_millis() as i64;
    (wall_ms - mono_ms).abs() > JUMP_THRESHOLD_MS
}

/// 設定画面の入力を確かめる。`host`、`host:port`、`[IPv6]:port`、IPv6 のアドレスだけ、を受け付ける。
pub fn parse_server(text: &str) -> Result<String, &'static str> {
    let t = text.trim();
    if t.is_empty() {
        return Err("サーバーを入力してください");
    }
    if t.contains("://") || t.contains(char::is_whitespace) || t.contains(['/', '?', '#']) {
        return Err("ホスト名 (と :ポート) だけを入力してください");
    }
    split_host_port(t).map(|_| t.to_string())
}

/// サーバーの文字を、ホストとポートに分ける。ポートが無ければ 123。
fn split_host_port(t: &str) -> Result<(String, u16), &'static str> {
    const BAD_PORT: &str = "ポート番号が正しくありません";
    const BAD_V6: &str = "IPv6 のアドレスが正しくありません";
    if let Some(rest) = t.strip_prefix('[') {
        let (host, after) = rest.split_once(']').ok_or(BAD_V6)?;
        host.parse::<Ipv6Addr>().map_err(|_| BAD_V6)?;
        let port = match after {
            "" => DEFAULT_PORT,
            p => parse_port(p.strip_prefix(':').ok_or(BAD_PORT)?).ok_or(BAD_PORT)?,
        };
        return Ok((host.to_string(), port));
    }
    match t.matches(':').count() {
        0 => Ok((t.to_string(), DEFAULT_PORT)),
        1 => {
            let (host, port) = t.split_once(':').expect("':' がある");
            if host.is_empty() {
                return Err("ホスト名を入力してください");
            }
            Ok((host.to_string(), parse_port(port).ok_or(BAD_PORT)?))
        }
        // コロンが 2 つ以上なら、角かっこの無い IPv6 のアドレス
        _ => {
            t.parse::<Ipv6Addr>().map_err(|_| BAD_V6)?;
            Ok((t.to_string(), DEFAULT_PORT))
        }
    }
}

fn parse_port(p: &str) -> Option<u16> {
    p.parse::<u16>().ok().filter(|&p| p != 0)
}

/// 1 回の応答から求めた値 (ナノ秒)。
#[derive(Clone, Copy, Debug, PartialEq)]
struct Sample {
    offset_ns: i128,
    delay_ns: i128,
    addr: SocketAddr,
}

/// サーバーに問い合わせて、ずれを求める。名前解決で出たアドレスを順に試す。
fn sync(server: &str) -> Result<Sample, String> {
    let (host, port) = split_host_port(server).map_err(str::to_string)?;
    let addrs: Vec<SocketAddr> = (host.as_str(), port)
        .to_socket_addrs()
        .map_err(|e| format!("名前解決に失敗: {e}"))?
        .collect();
    let mut last_err = "アドレスが見つからない".to_string();
    for addr in interleave(addrs).into_iter().take(4) {
        match sync_addr(addr) {
            Ok(s) => return Ok(s),
            Err(e) => last_err = format!("{addr}: {e}"),
        }
    }
    Err(last_err)
}

/// IPv6 と IPv4 を交互に並べる。IPv6 の経路が無いネットワークでも、IPv4 を試せるように。
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (mut a, mut b): (Vec<SocketAddr>, Vec<SocketAddr>) =
        addrs.iter().copied().partition(SocketAddr::is_ipv6);
    // 名前解決で先に出た方から始める
    if addrs.first().is_some_and(SocketAddr::is_ipv4) {
        std::mem::swap(&mut a, &mut b);
    }
    let mut out = Vec::with_capacity(addrs.len());
    let (mut a, mut b) = (a.into_iter(), b.into_iter());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

/// 1 つのアドレスに `SAMPLES` 回まで問い合わせ、往復が一番短い応答を選ぶ。
/// 最初の要求に応答が無ければ、そのアドレスはあきらめて次へ進む。
fn sync_addr(addr: SocketAddr) -> Result<Sample, String> {
    let bind: SocketAddr = match addr.ip() {
        IpAddr::V4(_) => (std::net::Ipv4Addr::UNSPECIFIED, 0).into(),
        IpAddr::V6(_) => (Ipv6Addr::UNSPECIFIED, 0).into(),
    };
    let sock = UdpSocket::bind(bind).map_err(|e| e.to_string())?;
    // connect しておくと、ほかの相手からの UDP は受け取らない
    sock.connect(addr).map_err(|e| e.to_string())?;
    sock.set_read_timeout(Some(TIMEOUT))
        .map_err(|e| e.to_string())?;

    let mut best: Option<Sample> = None;
    let mut last_err = String::new();
    for i in 0..SAMPLES {
        if i > 0 {
            std::thread::sleep(SAMPLE_GAP);
        }
        match query(&sock, addr) {
            Ok(s) if s.delay_ns > MAX_DELAY.as_nanos() as i128 => {
                last_err = format!("往復に時間がかかりすぎた ({} ms)", s.delay_ns / 1_000_000);
            }
            Ok(s) => {
                if best.is_none_or(|b| s.delay_ns < b.delay_ns) {
                    best = Some(s);
                }
            }
            // 拒否 (KoD) されたら、それ以上送らない
            Err(QueryError::Fatal(e)) => return best.ok_or(e),
            Err(QueryError::Retry(e)) if i == 0 => return Err(e),
            Err(QueryError::Retry(e)) => last_err = e,
        }
    }
    best.ok_or(last_err)
}

enum QueryError {
    /// もう一度送ってよい失敗 (タイムアウトなど)
    Retry(String),
    /// このサーバーにこれ以上送らない
    Fatal(String),
}

fn query(sock: &UdpSocket, addr: SocketAddr) -> Result<Sample, QueryError> {
    let nonce = random_u64();
    let req = request(nonce);
    let t1 = Utc::now();
    let started = Instant::now();
    sock.send(&req)
        .map_err(|e| QueryError::Retry(format!("送れない: {e}")))?;
    let mut buf = [0u8; 128];
    let deadline = started + TIMEOUT;
    loop {
        let n = match sock.recv(&mut buf) {
            Ok(n) => n,
            Err(e)
                if matches!(
                    e.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                return Err(QueryError::Retry("応答が無い".into()));
            }
            Err(e) => return Err(QueryError::Retry(format!("受け取れない: {e}"))),
        };
        // 受け取った時刻は、送った時刻 + 経過時間 (途中で時計が飛んでもずれない)
        let t4_ns = unix_ns(t1) + started.elapsed().as_nanos() as i128;
        match parse_reply(&buf[..n], nonce, unix_ns(t1), t4_ns) {
            Ok((offset_ns, delay_ns)) => {
                return Ok(Sample {
                    offset_ns,
                    delay_ns,
                    addr,
                });
            }
            Err(ReplyError::Mismatch) if Instant::now() < deadline => continue,
            Err(ReplyError::Mismatch) => return Err(QueryError::Retry("応答が合わない".into())),
            Err(ReplyError::Invalid(e)) => return Err(QueryError::Retry(e)),
            Err(ReplyError::KissOfDeath(code)) => {
                return Err(QueryError::Fatal(format!("サーバーに拒否された ({code})")));
            }
        }
    }
}

/// 48 バイトの要求。バージョン 4、クライアント。送信時刻の欄には乱数を入れ、応答の照合に使う。
fn request(nonce: u64) -> [u8; 48] {
    let mut p = [0u8; 48];
    p[0] = (4 << 3) | 3;
    p[40..48].copy_from_slice(&nonce.to_be_bytes());
    p
}

#[derive(Debug, PartialEq)]
enum ReplyError {
    /// 別の要求への応答など。待ち続けてよい
    Mismatch,
    Invalid(String),
    KissOfDeath(String),
}

/// 応答を確かめて、(ずれ, 往復時間) をナノ秒で返す。`t1`/`t4` は送った・受け取ったときのパソコンの時計。
fn parse_reply(p: &[u8], nonce: u64, t1: i128, t4: i128) -> Result<(i128, i128), ReplyError> {
    if p.len() < 48 {
        return Err(ReplyError::Invalid("応答が短い".into()));
    }
    let li = p[0] >> 6;
    let mode = p[0] & 0x7;
    let stratum = p[1];
    if mode != 4 {
        return Err(ReplyError::Mismatch);
    }
    if u64::from_be_bytes(p[24..32].try_into().expect("8 バイト")) != nonce {
        return Err(ReplyError::Mismatch);
    }
    if stratum == 0 {
        let code = String::from_utf8_lossy(&p[12..16])
            .trim_end_matches('\0')
            .to_string();
        return Err(ReplyError::KissOfDeath(code));
    }
    if li == 3 || stratum > 15 {
        return Err(ReplyError::Invalid("サーバーの時計が合っていない".into()));
    }
    let t2 = ntp_to_unix_ns(&p[32..40]);
    let t3 = ntp_to_unix_ns(&p[40..48]);
    if p[40..48].iter().all(|&b| b == 0) {
        return Err(ReplyError::Invalid("送信時刻が空".into()));
    }
    let offset = ((t2 - t1) + (t3 - t4)) / 2;
    let delay = ((t4 - t1) - (t3 - t2)).max(0);
    Ok((offset, delay))
}

/// NTP の 64 ビットの時刻 (1900 年起点) を、UNIX 時刻のナノ秒にする。
/// 秒の上位ビットが 0 なら 2036 年以降 (次の周期) とみなす (RFC 4330 の 3 節)。
fn ntp_to_unix_ns(b: &[u8]) -> i128 {
    let secs = u32::from_be_bytes(b[0..4].try_into().expect("4 バイト")) as i64;
    let frac = u32::from_be_bytes(b[4..8].try_into().expect("4 バイト")) as i128;
    let secs = if secs & 0x8000_0000 == 0 {
        secs + (1 << 32)
    } else {
        secs
    };
    (secs - NTP_UNIX_OFFSET) as i128 * 1_000_000_000 + ((frac * 1_000_000_000) >> 32)
}

fn unix_ns(t: DateTime<Utc>) -> i128 {
    t.timestamp() as i128 * 1_000_000_000 + t.timestamp_subsec_nanos() as i128
}

/// 照合用の乱数。標準の `RandomState` は OS の乱数で種を作り、作るたびに鍵が変わる。
fn random_u64() -> u64 {
    let mut h = RandomState::new().build_hasher();
    h.write_u8(0);
    h.finish()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ntp_bytes(unix_ns: i128) -> [u8; 8] {
        let secs = (unix_ns.div_euclid(1_000_000_000) as i64 + NTP_UNIX_OFFSET) as u64 as u32;
        let sub = unix_ns.rem_euclid(1_000_000_000);
        let frac = ((sub << 32) / 1_000_000_000) as u32;
        let mut b = [0u8; 8];
        b[0..4].copy_from_slice(&secs.to_be_bytes());
        b[4..8].copy_from_slice(&frac.to_be_bytes());
        b
    }

    fn reply(nonce: u64, t2: i128, t3: i128) -> [u8; 48] {
        let mut p = [0u8; 48];
        p[0] = (4 << 3) | 4;
        p[1] = 1;
        p[24..32].copy_from_slice(&nonce.to_be_bytes());
        p[32..40].copy_from_slice(&ntp_bytes(t2));
        p[40..48].copy_from_slice(&ntp_bytes(t3));
        p
    }

    const SEC: i128 = 1_000_000_000;

    #[test]
    fn timestamps_round_trip_across_eras() {
        // 2026 年と、2036 年の桁あふれのあと
        for t in [1_796_000_000 * SEC + 123_456_789, 2_100_000_000 * SEC] {
            let got = ntp_to_unix_ns(&ntp_bytes(t));
            assert!((got - t).abs() < 2, "{t} -> {got}");
        }
    }

    #[test]
    fn offset_and_delay_from_a_reply() {
        let t1 = 1_796_000_000 * SEC;
        // サーバーは 3 秒進んでいる。片道 50 ms、サーバーでの処理に 10 ms
        let t2 = t1 + 50_000_000 + 3 * SEC;
        let t3 = t2 + 10_000_000;
        let t4 = t1 + 110_000_000;
        let (offset, delay) = parse_reply(&reply(7, t2, t3), 7, t1, t4).unwrap();
        assert!((offset - 3 * SEC).abs() < 10, "{offset}");
        assert!((delay - 100_000_000).abs() < 10, "{delay}");
    }

    #[test]
    fn rejects_bad_replies() {
        let t = 1_796_000_000 * SEC;
        let ok = reply(7, t, t);
        assert_eq!(parse_reply(&ok, 8, t, t), Err(ReplyError::Mismatch));
        assert!(matches!(
            parse_reply(&ok[..40], 7, t, t),
            Err(ReplyError::Invalid(_))
        ));
        let mut kod = ok;
        kod[1] = 0;
        kod[12..16].copy_from_slice(b"RATE");
        assert_eq!(
            parse_reply(&kod, 7, t, t),
            Err(ReplyError::KissOfDeath("RATE".into()))
        );
        let mut unsync = ok;
        unsync[0] |= 3 << 6;
        assert!(matches!(
            parse_reply(&unsync, 7, t, t),
            Err(ReplyError::Invalid(_))
        ));
        let mut client = ok;
        client[0] = (4 << 3) | 3;
        assert_eq!(parse_reply(&client, 7, t, t), Err(ReplyError::Mismatch));
    }

    #[test]
    fn server_text() {
        assert_eq!(parse_server(" ntp.nict.jp "), Ok("ntp.nict.jp".into()));
        assert_eq!(
            split_host_port("ntp.nict.jp"),
            Ok(("ntp.nict.jp".into(), 123))
        );
        assert_eq!(
            split_host_port("time.example:1123"),
            Ok(("time.example".into(), 1123))
        );
        assert_eq!(split_host_port("[::1]:124"), Ok(("::1".into(), 124)));
        assert_eq!(split_host_port("[::1]"), Ok(("::1".into(), 123)));
        assert_eq!(
            split_host_port("2001:db8::1"),
            Ok(("2001:db8::1".into(), 123))
        );
        assert!(parse_server("").is_err());
        assert!(parse_server("ntp://ntp.nict.jp").is_err());
        assert!(parse_server("ntp.nict.jp/x").is_err());
        assert!(parse_server("a b").is_err());
        assert!(parse_server("host:0").is_err());
        assert!(parse_server("host:70000").is_err());
        assert!(parse_server(":123").is_err());
        assert!(parse_server("[::1").is_err());
        assert!(parse_server("1:2:zz").is_err());
    }

    #[test]
    fn interleaves_address_families() {
        let a: Vec<SocketAddr> = ["[::1]:123", "[::2]:123", "[::3]:123", "1.1.1.1:123"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        let got = interleave(a.clone());
        assert_eq!(got, vec![a[0], a[3], a[1], a[2]]);
        let b: Vec<SocketAddr> = ["1.1.1.1:123", "[::1]:123"]
            .iter()
            .map(|s| s.parse().unwrap())
            .collect();
        assert_eq!(interleave(b.clone()), b);
    }

    #[test]
    fn detects_clock_jumps() {
        let mono = Instant::now();
        let wall = Utc::now();
        let later = mono + Duration::from_secs(60);
        assert!(!clock_jumped(
            mono,
            wall,
            later,
            wall + chrono::Duration::seconds(60)
        ));
        assert!(!clock_jumped(
            mono,
            wall,
            later,
            wall + chrono::Duration::milliseconds(60_300)
        ));
        assert!(clock_jumped(
            mono,
            wall,
            later,
            wall + chrono::Duration::seconds(62)
        ));
        assert!(clock_jumped(
            mono,
            wall,
            later,
            wall + chrono::Duration::seconds(58)
        ));
    }

    /// 手元に立てた偽のサーバーで、ずれが 5 秒と求まる。違う照合値の応答は無視する。
    #[test]
    fn queries_a_local_server() {
        let server = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = server.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            let mut buf = [0u8; 48];
            let (n, from) = server.recv_from(&mut buf).unwrap();
            assert_eq!(n, 48);
            let nonce = u64::from_be_bytes(buf[40..48].try_into().unwrap());
            let now = unix_ns(Utc::now()) + 5 * SEC;
            // 先に照合値の違う応答を送る (無視されるはず)
            server
                .send_to(&reply(nonce.wrapping_add(1), now, now), from)
                .unwrap();
            server.send_to(&reply(nonce, now, now), from).unwrap();
        });
        let sock = UdpSocket::bind("127.0.0.1:0").unwrap();
        sock.connect(addr).unwrap();
        sock.set_read_timeout(Some(TIMEOUT)).unwrap();
        let s = match query(&sock, addr) {
            Ok(s) => s,
            Err(QueryError::Retry(e) | QueryError::Fatal(e)) => panic!("{e}"),
        };
        handle.join().unwrap();
        assert!(
            (s.offset_ns - 5 * SEC).abs() < 200_000_000,
            "{}",
            s.offset_ns
        );
        assert_eq!(s.addr, addr);
    }

    /// 実際のサーバーに問い合わせる。`cargo test -- --ignored ntp_real` で手で動かす。
    #[test]
    #[ignore]
    fn ntp_real_server() {
        let s = sync("ntp.nict.jp").unwrap();
        eprintln!(
            "offset {:+.3}s delay {:.3}s via {}",
            s.offset_ns as f64 / 1e9,
            s.delay_ns as f64 / 1e9,
            s.addr
        );
    }
}
