//! 画面の「今」。リプレイでは、現実の時計を過去の時刻に対応づけた時計を使う。
//!
//! NTP で合わせているときは、パソコンの時計に測ったずれを足したものを「今」にする
//! (`now`)。ずれは `net::ntp` が入れる。合わせていなければ 0。

use std::sync::atomic::{AtomicI64, Ordering};

use chrono::{DateTime, Utc};

/// パソコンの時計に足すずれ (マイクロ秒)
static OFFSET_US: AtomicI64 = AtomicI64::new(0);

/// いまの時刻。NTP で合わせていれば、そのずれを足す。
pub fn now() -> DateTime<Utc> {
    Utc::now() + offset()
}

/// いま足しているずれ。
pub fn offset() -> chrono::Duration {
    chrono::Duration::microseconds(OFFSET_US.load(Ordering::Relaxed))
}

pub fn set_offset(offset: chrono::Duration) {
    let us = offset.num_microseconds().unwrap_or(0);
    OFFSET_US.store(us, Ordering::Relaxed);
}

pub fn clear_offset() {
    OFFSET_US.store(0, Ordering::Relaxed);
}

/// 再生時刻 = `start` + (現実の時刻 − `anchor`)。1 倍速。
///
/// rsquake とテストサーバーは別のプロセスなので、同じ `start` と `anchor` を渡して時間軸をそろえる。
/// 両方が同じパソコンの時計を見る必要があるので、NTP のずれは足さない。
#[derive(Clone, Copy, Debug)]
pub struct SimClock {
    /// 再生を始める時刻 (リプレイ上の時刻)
    pub start: DateTime<Utc>,
    /// `start` に当たる現実の時刻
    pub anchor: DateTime<Utc>,
}

impl SimClock {
    pub fn new(start: DateTime<Utc>, anchor: DateTime<Utc>) -> Self {
        Self { start, anchor }
    }

    pub fn at(&self, wall: DateTime<Utc>) -> DateTime<Utc> {
        self.start + (wall - self.anchor)
    }

    pub fn now(&self) -> DateTime<Utc> {
        self.at(Utc::now())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_wall_time_onto_the_replay_time() {
        let start: DateTime<Utc> = "2026-01-01T00:00:30Z".parse().unwrap();
        let anchor: DateTime<Utc> = "2030-01-01T00:00:00Z".parse().unwrap();
        let c = SimClock::new(start, anchor);
        assert_eq!(c.at(anchor), start);
        assert_eq!(
            c.at(anchor + chrono::Duration::seconds(51)).to_rfc3339(),
            "2026-01-01T00:01:21+00:00"
        );
        // 起点より前の現実の時刻は、起点より前の再生時刻になる
        assert!(c.at(anchor - chrono::Duration::seconds(1)) < start);
    }
}
