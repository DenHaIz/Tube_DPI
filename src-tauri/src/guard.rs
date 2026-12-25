//! Сторож: когда вообще трогать работающую стратегию. Только решения, без сети и движка, — проверяется тестами.
//!
//! До 1.3 сторож уходил с рабочей стратегии: три неудачные проверки подряд (сбой у провайдера, перегруженная сеть,
//! ошибка самой проверки) запускали подбор, а подбор включал «лучшую из неполных». Теперь:
//! - чем дольше стратегия работала, тем больше нужно доказательств, что сломалась именно она;
//! - из-за мелочей (превью, картинки Discord, замечания) проверенная стратегия не меняется никогда;
//! - смена — только если другая прошла три круга, а прежняя сразу после этого снова не работает (lib.rs, pick);
//! - у первых стратегий подбора не работает одно и то же — дело в сайте или провайдере: остаётся прежняя.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::checks::CheckResult;

/// Сколько удачных проверок делают стратегию проверенной (сторож проверяет раз в 3–5 минут — это около 40 минут).
const STABLE_AFTER: u32 = 10;
/// Столько стратегий подряд с одним и тем же сбоем — дело не в них.
pub const OUTAGE_AFTER: usize = 6;

/// Как долго стратегия работает в этой сети.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Trust {
    /// Удачных проверок; подтверждённая поломка уменьшает вчетверо, а не обнуляет.
    pub ok: u32,
}

impl Trust {
    pub fn stable(&self) -> bool {
        self.ok >= STABLE_AFTER
    }

    /// true — пора сохранить (на диск — раз в 5 проверок, а не каждую).
    pub fn passed(&mut self) -> bool {
        self.ok = (self.ok + 1).min(1000);
        self.ok <= STABLE_AFTER || self.ok % 5 == 0
    }

    pub fn broke(&mut self) {
        self.ok /= 4;
    }
}

/// Без чего обход бесполезен: YouTube, видео или вход в Discord. Остальное — мелочи.
const MAIN: [&str; 3] = ["youtube", "video", "discord"];

fn failed(r: &[CheckResult]) -> Vec<&'static str> {
    r.iter().filter(|c| !c.ok && !c.skipped()).map(|c| c.id).collect()
}

/// Сколько главного работает — чтобы сравнить неполные стратегии.
pub fn main_ok(r: &[CheckResult]) -> usize {
    r.iter().filter(|c| c.ok && MAIN.contains(&c.id)).count()
}

/// Главное, что не работает в обеих проверках подряд: разные сбои раз от раза — помехи в сети.
pub fn broken_twice(a: &[CheckResult], b: &[CheckResult]) -> bool {
    let b = failed(b);
    failed(a).iter().any(|x| MAIN.contains(x) && b.contains(x))
}

/// Discord работает, но не весь: молчит часть адресов, картинки или обновления. Программа Discord берёт адрес наугад и
/// через раз зависает. Счёт проверок подряд; одна удачная его обнуляет. Не работает само главное — это уже не «не весь»,
/// им занимается `Guard`.
pub fn discord_partial(r: &[CheckResult]) -> bool {
    failed(r).iter().all(|b| !MAIN.contains(b)) && r.iter().any(|c| matches!(c.id, "discord" | "files") && !c.skipped() && (!c.ok || c.warn.is_some()))
}

#[derive(Debug, PartialEq)]
pub enum Verdict {
    /// Подождать и проверить ещё раз: которая неудача и сколько нужно.
    Wait(Duration, u32, u32),
    /// Мелочь у проверенной стратегии: только показать.
    Leave,
    /// Чинить (перезапуск, режим видео), не помогло — искать замену.
    Act,
}

/// Счёт неудач подряд.
#[derive(Default)]
pub struct Guard {
    fails: u32,
    /// Что не работало во всех проверках серии: разные сбои раз от раза — помехи в сети, а не стратегия.
    broken: Vec<&'static str>,
}

impl Guard {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Проверка прошла. true — до этого были неудачи.
    pub fn ok(&mut self) -> bool {
        let had = self.fails > 0;
        self.reset();
        had
    }

    pub fn fail(&mut self, res: &[CheckResult], stable: bool) -> Verdict {
        let bad = failed(res);
        self.broken.retain(|b| bad.contains(b));
        if self.broken.is_empty() {
            self.broken = bad;
            self.fails = 0;
        }
        self.fails += 1;
        let main = self.broken.iter().any(|b| MAIN.contains(b));
        if stable && !main {
            return Verdict::Leave;
        }
        let need = match (stable, main) {
            (false, true) => 3,
            _ => 5,
        };
        if self.fails < need {
            let pause = match (stable, self.fails) {
                (false, _) if main => 10,
                (_, 0..3) => 20,
                _ => 40,
            };
            return Verdict::Wait(Duration::from_secs(pause), self.fails, need);
        }
        self.reset();
        Verdict::Act
    }
}

/// Подбор вместо сломавшейся стратегии: пора ли остановиться, потому что дело не в стратегиях. Следит, есть ли сбой,
/// общий для всех проверенных.
#[derive(Default)]
pub struct Outage {
    tried: usize,
    common: Vec<&'static str>,
}

impl Outage {
    pub fn add(&mut self, res: &[CheckResult]) -> bool {
        let bad = failed(res);
        if self.tried == 0 {
            self.common = bad;
        } else {
            self.common.retain(|c| bad.contains(c));
        }
        self.tried += 1;
        self.tried >= OUTAGE_AFTER && !self.common.is_empty()
    }
}

#[derive(Debug, PartialEq)]
pub enum Choice {
    /// Оставить прежнюю: снова работает.
    KeepWorking,
    /// Оставить прежнюю: лучше ничего нет.
    KeepBroken,
    Switch,
}

/// Последнее слово — у прежней стратегии: `old` — её проверка сразу после подбора, `new` — лучшей из найденных.
pub fn choose(old: &[CheckResult], new: Option<&[CheckResult]>) -> Choice {
    if crate::checks::passed(old) {
        return Choice::KeepWorking;
    }
    match new {
        Some(n) if crate::checks::passed(n) || main_ok(n) > main_ok(old) => Choice::Switch,
        _ => Choice::KeepBroken,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn partial_discord_is_noticed() {
        let mut r = vec![CheckResult::sample("youtube", true), CheckResult::sample("discord", true), CheckResult::sample("files", true)];
        assert!(!discord_partial(&r));
        r[2].warn = Some("картинки: отвечает 3 из 5 адресов".into());
        assert!(discord_partial(&r));
        // Discord не подключается вовсе — это поломка, а не «не весь».
        r[1].ok = false;
        assert!(!discord_partial(&r));
    }

    #[test]
    fn same_main_failure_twice() {
        assert!(broken_twice(&res(&["discord", "files"]), &res(&["discord"])));
        assert!(!broken_twice(&res(&["discord"]), &res(&["youtube"])));
        assert!(!broken_twice(&res(&["discord"]), &res(&[])));
        assert!(!broken_twice(&res(&["thumbs", "files"]), &res(&["thumbs", "files"])));
    }

    fn res(bad: &[&str]) -> Vec<CheckResult> {
        ["youtube", "video", "thumbs", "discord", "files", "voice"].map(|id| CheckResult::sample(id, !bad.contains(&id))).to_vec()
    }

    fn acts(stable: bool, seq: &[&[&str]]) -> Option<usize> {
        let mut g = Guard::default();
        seq.iter().position(|bad| if bad.is_empty() { g.ok(); false } else { g.fail(&res(bad), stable) == Verdict::Act })
    }

    #[test]
    fn stable_needs_more_proof() {
        let yt: &[&str] = &["youtube"];
        assert_eq!(acts(false, &[yt; 9]), Some(2));
        assert_eq!(acts(true, &[yt; 9]), Some(4));
        // Одна удачная проверка посреди сбоев — счёт заново.
        assert_eq!(acts(true, &[yt, yt, yt, yt, &[], yt, yt, yt, yt]), None);
        // Сбои каждый раз разные — помехи в сети.
        assert_eq!(acts(false, &[yt, &["discord"], yt, &["discord"], yt, &["video"]]), None);
    }

    #[test]
    fn small_things_never_touch_stable() {
        let mut g = Guard::default();
        for _ in 0..50 {
            assert_eq!(g.fail(&res(&["thumbs", "files"]), true), Verdict::Leave);
        }
        let files: &[&str] = &["files"];
        assert_eq!(acts(false, &[files; 9]), Some(4));
    }

    #[test]
    fn same_failure_everywhere_is_an_outage() {
        let mut o = Outage::default();
        let n = (1..20).find(|_| o.add(&res(&["discord"])));
        assert_eq!(n, Some(OUTAGE_AFTER));
        let mut o = Outage::default();
        assert!(!(0..20).any(|i| o.add(&res(if i % 2 == 0 { &["discord"] } else { &["youtube"] }))));
    }

    #[test]
    fn old_strategy_has_the_last_word() {
        assert_eq!(choose(&res(&[]), Some(&res(&[]))), Choice::KeepWorking);
        assert_eq!(choose(&res(&["discord"]), Some(&res(&[]))), Choice::Switch);
        // «Лучшая из неполных» не вытесняет прежнюю, если главного работает столько же.
        assert_eq!(choose(&res(&["discord"]), Some(&res(&["video"]))), Choice::KeepBroken);
        assert_eq!(choose(&res(&["discord", "files"]), Some(&res(&["discord"]))), Choice::KeepBroken);
        assert_eq!(choose(&res(&["youtube", "video", "discord"]), Some(&res(&["discord"]))), Choice::Switch);
        assert_eq!(choose(&res(&["youtube"]), None), Choice::KeepBroken);
    }

    #[test]
    fn trust_grows_and_survives_one_break() {
        let mut t = Trust::default();
        (0..60).for_each(|_| {
            t.passed();
        });
        assert!(t.stable());
        t.broke();
        assert!(t.stable());
        t.broke();
        assert!(!t.stable());
    }
}
