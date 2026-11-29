//! 「予想最大震度が○○以上」の条件。効果音と、今後追加する OS 通知で共通に使う。
//! 通知の条件も効果音とは別の設定として、この型を持たせる。

use serde::de::IgnoredAny;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::report::{EewReport, Shindo};

/// 鳴らす (通知する) 最小の予想最大震度。選べるのは震度 1〜7。
///
/// 震度 1 は、震度 0 の予想も含む既知の震度すべてを通す。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MinIntensity(Shindo);

impl Default for MinIntensity {
    fn default() -> Self {
        Self(Shindo::ONE)
    }
}

impl MinIntensity {
    /// 選べる震度の範囲 (序数)。
    pub const MIN_INDEX: u8 = 1;
    pub const MAX_INDEX: u8 = 9;

    pub fn new(shindo: Shindo) -> Self {
        Self(shindo.max(Shindo::ONE))
    }

    pub fn from_index(i: u8) -> Self {
        Shindo::from_index(i).map_or_else(Self::default, Self::new)
    }

    pub fn index(self) -> u8 {
        self.0.index()
    }

    pub fn shindo(self) -> Shindo {
        self.0
    }

    /// 「震度 5弱」のような表示用の名前。
    pub fn label(self) -> &'static str {
        self.0.label()
    }

    /// 予想最大震度が条件を満たすか。不明 (`None`) の扱いは下限と別に指定する。
    pub fn admits(self, max: Option<Shindo>, include_unknown: bool) -> bool {
        match max {
            None => include_unknown,
            Some(m) => self.0 <= Shindo::ONE || m >= self.0,
        }
    }

    pub fn admits_report(self, report: &EewReport, include_unknown: bool) -> bool {
        self.admits(report.expected_max_shindo(), include_unknown)
    }
}

impl Serialize for MinIntensity {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0.code())
    }
}

/// 読めない値でも設定ファイル全体は読めるよう、既定値 (すべて) に戻す。
impl<'de> Deserialize<'de> for MinIntensity {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(untagged)]
        enum Raw {
            Text(String),
            Number(i64),
            Other(IgnoredAny),
        }
        let shindo = match Raw::deserialize(d)? {
            Raw::Text(s) => Shindo::parse_ja(&s),
            Raw::Number(n) => u8::try_from(n)
                .ok()
                .and_then(|n| Shindo::parse(&n.to_string())),
            Raw::Other(_) => None,
        };
        Ok(shindo.map_or_else(Self::default, Self::new))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(code: &str) -> Shindo {
        Shindo::parse(code).unwrap()
    }

    #[derive(Debug, Deserialize, Serialize, PartialEq)]
    struct Holder {
        min: MinIntensity,
    }

    #[test]
    fn default_admits_all_known_intensities() {
        let m = MinIntensity::default();
        assert!(m.admits(Some(s("0")), false));
        assert!(m.admits(Some(s("1")), false));
        assert!(m.admits(Some(s("7")), false));
    }

    #[test]
    fn admits_at_or_above_the_threshold() {
        let m = MinIntensity::new(s("5-"));
        assert!(!m.admits(Some(s("4")), true));
        assert!(m.admits(Some(s("5-")), true));
        assert!(m.admits(Some(s("5+")), true));
        assert!(m.admits(Some(s("7")), true));
        let m = MinIntensity::new(s("6+"));
        assert!(!m.admits(Some(s("6-")), true));
        assert!(m.admits(Some(s("6+")), true));
    }

    #[test]
    fn unknown_intensity_is_independent_of_the_threshold() {
        for threshold in [MinIntensity::default(), MinIntensity::new(s("7"))] {
            assert!(threshold.admits(None, true));
            assert!(!threshold.admits(None, false));
        }
    }

    #[test]
    fn below_one_is_raised_to_one() {
        assert_eq!(MinIntensity::new(s("0")), MinIntensity::default());
        assert_eq!(MinIntensity::from_index(0), MinIntensity::default());
        assert_eq!(MinIntensity::from_index(200), MinIntensity::default());
        assert_eq!(MinIntensity::from_index(7).label(), "6弱");
    }

    #[test]
    fn roundtrips_through_toml() {
        for i in MinIntensity::MIN_INDEX..=MinIntensity::MAX_INDEX {
            let h = Holder {
                min: MinIntensity::from_index(i),
            };
            let back: Holder = toml::from_str(&toml::to_string(&h).unwrap()).unwrap();
            assert_eq!(back, h);
        }
        let h: Holder = toml::from_str("min = \"5+\"").unwrap();
        assert_eq!(h.min.label(), "5強");
    }

    #[test]
    fn unreadable_values_fall_back_to_default() {
        for text in ["min = \"abc\"", "min = 99", "min = true", "min = -1"] {
            let h: Holder = toml::from_str(text).unwrap();
            assert_eq!(h.min, MinIntensity::default(), "{text}");
        }
        let h: Holder = toml::from_str("min = 3").unwrap();
        assert_eq!(h.min.label(), "3");
        let h: Holder = toml::from_str("min = \"5弱\"").unwrap();
        assert_eq!(h.min.label(), "5弱");
    }
}
