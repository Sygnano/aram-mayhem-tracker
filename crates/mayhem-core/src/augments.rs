//! Augment offers: *when* one is due (from the Live Client Data API, used only to label stages)
//! and *what* is on screen (from OCR readings), reduced to a small stream of events.

use serde::{Deserialize, Serialize};

use crate::GameSeconds;

/// Riot augment id, as in CommunityDragon `cherry-augments.json`.
pub type AugmentId = i64;

/// The card counts an offer comes in: three, and since late 2026 sometimes four (D-095). Every
/// list of cards below is as long as the offer it belongs to.
pub const OFFER_COUNTS: [usize; 2] = [3, 4];

/// A point in the game at which an augment offer is unlocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum AugmentTrigger {
    GameStart,
    Level { level: u8 },
}

/// The levels aramkit's stages stand for: 1 (game start), 7, 11 and 15 — confirmed in game
/// (2026-09-29), with one reroll per card. Only used to number stages; offers themselves are
/// detected on screen, and the game can open more of them than there are stages (D-093).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AugmentSchedule {
    pub triggers: Vec<AugmentTrigger>,
}

impl Default for AugmentSchedule {
    fn default() -> Self {
        Self {
            triggers: vec![
                AugmentTrigger::GameStart,
                AugmentTrigger::Level { level: 7 },
                AugmentTrigger::Level { level: 11 },
                AugmentTrigger::Level { level: 15 },
            ],
        }
    }
}

impl AugmentSchedule {
    /// How many offers a champion of `level` has unlocked so far.
    pub fn stages_unlocked(&self, level: u8) -> u8 {
        self.triggers
            .iter()
            .filter(|t| match t {
                AugmentTrigger::GameStart => true,
                AugmentTrigger::Level { level: l } => level >= *l,
            })
            .count() as u8
    }

    /// The stage whose level is nearest to `level`, 1-based. A tie goes to the earlier stage.
    pub fn nearest_stage(&self, level: u8) -> u8 {
        let distance = |t: &AugmentTrigger| match t {
            AugmentTrigger::GameStart => level.abs_diff(1),
            AugmentTrigger::Level { level: l } => level.abs_diff(*l),
        };
        self.triggers.iter().enumerate().min_by_key(|(_, t)| distance(t)).map_or(1, |(i, _)| i as u8 + 1)
    }
}

/// One OCR pass over the card title regions, after name matching: one slot per card on screen,
/// left to right. Empty when no cards are on screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OfferReading {
    pub slots: Vec<Option<AugmentId>>,
}

impl OfferReading {
    /// No cards: what a pass with nothing on screen reads.
    pub fn none() -> Self {
        Self::default()
    }

    pub fn recognised(&self) -> usize {
        self.slots.iter().filter(|s| s.is_some()).count()
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Offer {
    /// aramkit's stage number, 1-4: the one nearest the level the offer opened at, however many
    /// offers came before it. It stays fixed while the offer is open.
    pub stage: u8,
    /// One per card, left to right: three or four (D-095).
    pub slots: Vec<Option<AugmentId>>,
    pub shown_at: GameSeconds,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum OfferEvent {
    Shown {
        offer: Offer,
    },
    /// One or more cards changed while the offer stayed open (a reroll).
    Changed {
        offer: Offer,
    },
    Closed {
        offer: Offer,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OfferTrackerConfig {
    /// Cards that must be recognised for a reading to count as "offer visible".
    pub min_recognised: usize,
    /// Consecutive visible readings before an offer is announced.
    pub show_after: u32,
    /// Consecutive non-visible readings before an offer is considered closed.
    pub close_after: u32,
    /// Consecutive readings that must agree before a single card is considered rerolled.
    pub change_after: u32,
}

impl Default for OfferTrackerConfig {
    fn default() -> Self {
        Self { min_recognised: 2, show_after: 2, close_after: 3, change_after: 2 }
    }
}

/// Turns noisy per-frame readings into offer events. Tolerates a card that fails to read on some
/// frames (the previous value is kept) and single-frame misreads (changes need agreement).
#[derive(Debug, Clone, Default)]
pub struct OfferTracker {
    cfg: OfferTrackerConfig,
    current: Option<Offer>,
    /// The highest stage an offer has closed at. Not a count of offers: several can share a stage.
    stages_seen: u8,
    visible_streak: u32,
    hidden_streak: u32,
    /// One per card of the current offer.
    pending_change: Vec<Option<(AugmentId, u32)>>,
    first_candidate: Option<OfferReading>,
    /// The last offer that closed. The in-game button hides and re-shows the cards without
    /// picking, so an offer that reappears with the same cards is the same stage, not a new one.
    last_closed: Option<Offer>,
    /// Every augment that has been on screen this game.
    ///
    /// An augment you rerolled away, and the two you did not take when you picked, are gone from
    /// the pool for the rest of the game - and so is the one you took, since you have it. So every
    /// id that has ever appeared can be struck off the list, which is why this does not need to
    /// know *which* card was picked. Nothing in the allowed data sources reports that anyway.
    seen: std::collections::BTreeSet<AugmentId>,
}

impl OfferTracker {
    pub fn new(cfg: OfferTrackerConfig) -> Self {
        Self { cfg, ..Default::default() }
    }

    pub fn current(&self) -> Option<&Offer> {
        self.current.as_ref()
    }

    pub fn stages_seen(&self) -> u8 {
        self.stages_seen
    }

    /// Every augment seen on screen this game, rerolled or not.
    pub fn seen_augments(&self) -> &std::collections::BTreeSet<AugmentId> {
        &self.seen
    }

    fn remember(&mut self, slots: &[Option<AugmentId>]) {
        self.seen.extend(slots.iter().flatten().copied());
    }

    /// Feed a reading taken at `at`. `stage` comes from [`AugmentSchedule::nearest_stage`] and is
    /// what an offer opening on this reading takes.
    ///
    /// A reading with a different number of cards from the open offer is not that offer: the
    /// counts are fixed while an offer is up, so it counts against the open offer like an empty
    /// reading, which closes it, and the new cards then open their own.
    pub fn feed(&mut self, at: GameSeconds, reading: OfferReading, stage: u8) -> Option<OfferEvent> {
        let same_count = self.current.as_ref().is_none_or(|o| o.slots.len() == reading.slots.len());
        let visible = same_count && reading.recognised() >= self.cfg.min_recognised;
        if visible {
            self.visible_streak += 1;
            self.hidden_streak = 0;
        } else {
            self.hidden_streak += 1;
            self.visible_streak = 0;
        }

        match self.current.take() {
            None => {
                if !visible {
                    self.first_candidate = None;
                    return None;
                }
                let merged = match self.first_candidate.take() {
                    Some(prev) if prev.slots.len() == reading.slots.len() => merge(prev, reading),
                    // A different number of cards is a different candidate (D-095): the readings
                    // before it agreed on other cards, so the count towards showing starts over.
                    Some(_) => {
                        self.visible_streak = 1;
                        reading
                    }
                    None => reading,
                };
                if self.visible_streak < self.cfg.show_after {
                    self.first_candidate = Some(merged);
                    return None;
                }
                let reopened = self.last_closed.as_ref().filter(|last| same_cards(&last.slots, &merged.slots));
                let stage = reopened.map_or(stage, |last| last.stage);
                self.pending_change = vec![None; merged.slots.len()];
                let offer = Offer { stage, slots: merged.slots, shown_at: at };
                self.remember(&offer.slots);
                self.current = Some(offer.clone());
                Some(OfferEvent::Shown { offer })
            }
            Some(mut offer) => {
                if !visible {
                    if self.hidden_streak >= self.cfg.close_after {
                        self.stages_seen = self.stages_seen.max(offer.stage);
                        self.pending_change = Default::default();
                        self.last_closed = Some(offer.clone());
                        return Some(OfferEvent::Closed { offer });
                    }
                    self.current = Some(offer);
                    return None;
                }
                let mut changed = false;
                for i in 0..offer.slots.len() {
                    match (offer.slots[i], reading.slots[i]) {
                        (_, None) => {}
                        (None, Some(new)) => {
                            offer.slots[i] = Some(new);
                            changed = true;
                        }
                        (Some(old), Some(new)) if old == new => self.pending_change[i] = None,
                        (Some(_), Some(new)) => {
                            let count = match self.pending_change[i] {
                                Some((id, n)) if id == new => n + 1,
                                _ => 1,
                            };
                            if count >= self.cfg.change_after {
                                offer.slots[i] = Some(new);
                                self.pending_change[i] = None;
                                changed = true;
                            } else {
                                self.pending_change[i] = Some((new, count));
                            }
                        }
                    }
                }
                self.remember(&offer.slots);
                self.current = Some(offer.clone());
                changed.then_some(OfferEvent::Changed { offer })
            }
        }
    }

    /// Forget everything; call on game end.
    pub fn reset(&mut self) {
        *self = Self::new(self.cfg);
    }
}

/// The same number of cards, at least two of them identical in the same position.
fn same_cards(a: &[Option<AugmentId>], b: &[Option<AugmentId>]) -> bool {
    a.len() == b.len() && a.iter().zip(b).filter(|(x, y)| x.is_some() && x == y).count() >= 2
}

/// Fills the slots `next` could not name from `prev`, when both read the same number of cards. A
/// different count is a different offer, so nothing carries over.
fn merge(prev: OfferReading, next: OfferReading) -> OfferReading {
    if prev.slots.len() != next.slots.len() {
        return next;
    }
    let mut out = next;
    for (slot, old) in out.slots.iter_mut().zip(prev.slots) {
        if slot.is_none() {
            *slot = old;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A rerolled card is gone from the pool for the rest of the game, and so are the cards you did
    /// not take, so every id that has ever been on screen is remembered.
    #[test]
    fn every_augment_ever_shown_is_remembered() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        let show = |ids: [Option<AugmentId>; 3]| OfferReading { slots: ids.to_vec() };

        for _ in 0..2 {
            t.feed(10.0, show([Some(1), Some(2), Some(3)]), 1);
        }
        assert_eq!(t.seen_augments().iter().copied().collect::<Vec<_>>(), [1, 2, 3]);

        // Reroll the third card: both the old and the new id are out of the pool.
        for _ in 0..3 {
            t.feed(12.0, show([Some(1), Some(2), Some(9)]), 1);
        }
        assert_eq!(t.seen_augments().iter().copied().collect::<Vec<_>>(), [1, 2, 3, 9]);

        // A later stage adds to the set rather than replacing it.
        for _ in 0..4 {
            t.feed(30.0, show([None, None, None]), 1);
        }
        for _ in 0..2 {
            t.feed(40.0, show([Some(4), Some(5), Some(6)]), 2);
        }
        assert_eq!(t.seen_augments().iter().copied().collect::<Vec<_>>(), [1, 2, 3, 4, 5, 6, 9]);

        t.reset();
        assert!(t.seen_augments().is_empty(), "a new game starts from nothing");
    }

    fn r(a: Option<i64>, b: Option<i64>, c: Option<i64>) -> OfferReading {
        OfferReading { slots: vec![a, b, c] }
    }

    #[test]
    fn schedule_counts_unlocked_stages() {
        let s = AugmentSchedule::default();
        assert_eq!(s.stages_unlocked(1), 1);
        assert_eq!(s.stages_unlocked(7), 2);
        assert_eq!(s.stages_unlocked(14), 3);
        assert_eq!(s.stages_unlocked(18), 4);
    }

    #[test]
    fn a_level_maps_to_the_nearest_stage_and_a_tie_to_the_earlier_one() {
        let s = AugmentSchedule::default();
        let stages: Vec<u8> = (1..=18).map(|level| s.nearest_stage(level)).collect();
        //                level: 1  2  3  4  5  6  7  8  9 10 11 12 13 14 15 16 17 18
        assert_eq!(stages, [1, 1, 1, 1, 2, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 4]);
    }

    #[test]
    fn a_schedule_with_nothing_in_it_is_stage_one() {
        assert_eq!(AugmentSchedule { triggers: vec![] }.nearest_stage(9), 1);
    }

    #[test]
    fn show_reroll_close_cycle() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        assert_eq!(t.feed(1.0, r(Some(1), None, Some(3)), 1), None);
        // Second visible reading fills the missing card and announces the offer.
        let ev = t.feed(1.5, r(None, Some(2), Some(3)), 1).unwrap();
        assert_eq!(
            ev,
            OfferEvent::Shown { offer: Offer { stage: 1, slots: vec![Some(1), Some(2), Some(3)], shown_at: 1.5 } }
        );

        // A single-frame misread of card 2 is ignored...
        assert_eq!(t.feed(2.0, r(Some(1), Some(9), Some(3)), 1), None);
        assert_eq!(t.feed(2.5, r(Some(1), Some(2), Some(3)), 1), None);
        // ...but a consistent change is a reroll.
        assert_eq!(t.feed(3.0, r(Some(1), Some(7), None), 1), None);
        match t.feed(3.5, r(Some(1), Some(7), Some(3)), 1) {
            Some(OfferEvent::Changed { offer }) => assert_eq!(offer.slots, [Some(1), Some(7), Some(3)]),
            other => panic!("expected Changed, got {other:?}"),
        }

        // Closing needs three misses; one blip does not close it.
        assert_eq!(t.feed(4.0, r(None, None, None), 1), None);
        assert_eq!(t.feed(4.5, r(Some(1), Some(7), Some(3)), 1), None);
        assert_eq!(t.feed(5.0, r(None, None, None), 1), None);
        assert_eq!(t.feed(5.5, r(None, None, None), 1), None);
        assert!(matches!(t.feed(6.0, r(None, None, None), 1), Some(OfferEvent::Closed { .. })));
        assert_eq!(t.stages_seen(), 1);
        assert!(t.current().is_none());
    }

    #[test]
    fn stage_numbering_catches_up_when_started_mid_game() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        t.feed(900.0, r(Some(1), Some(2), Some(3)), 3);
        match t.feed(900.5, r(Some(1), Some(2), Some(3)), 3) {
            Some(OfferEvent::Shown { offer }) => assert_eq!(offer.stage, 3),
            other => panic!("{other:?}"),
        }
    }

    /// Six offers in a game: aramkit has four stages, so counting them asked for a stage 5 and a
    /// stage 6 no pool answers, and put a bonus offer in a stage above the one it was offered at.
    #[test]
    fn extra_offers_share_a_stage_instead_of_counting_past_the_last_one() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        let schedule = AugmentSchedule::default();
        let hidden = r(None, None, None);
        let levels = [1, 7, 9, 11, 13, 15];

        let mut stages = Vec::new();
        for (i, level) in (0i64..).zip(levels) {
            let cards = r(Some(10 * i + 1), Some(10 * i + 2), Some(10 * i + 3));
            let stage = schedule.nearest_stage(level);
            t.feed(i as f64, cards.clone(), stage);
            match t.feed(i as f64 + 0.5, cards.clone(), stage) {
                Some(OfferEvent::Shown { offer }) => stages.push(offer.stage),
                other => panic!("{other:?}"),
            }
            for _ in 0..3 {
                t.feed(i as f64 + 0.6, hidden.clone(), stage);
            }
        }
        assert_eq!(stages, [1, 2, 2, 3, 3, 4]);
        assert_eq!(t.stages_seen(), 4);
    }

    /// The level can move on while the cards are up, and the panel must not change under the player.
    #[test]
    fn an_offer_keeps_the_stage_it_opened_at() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        let offer = r(Some(1), Some(2), Some(3));
        t.feed(0.0, offer.clone(), 2);
        t.feed(0.5, offer.clone(), 2);
        t.feed(1.0, offer.clone(), 3);
        assert_eq!(t.current().map(|o| o.stage), Some(2));
    }

    #[test]
    fn hiding_and_reshowing_keeps_the_stage() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        let offer = r(Some(1), Some(2), Some(3));
        let hidden = r(None, None, None);
        t.feed(0.0, offer.clone(), 1);
        assert!(matches!(t.feed(0.5, offer.clone(), 1), Some(OfferEvent::Shown { offer: Offer { stage: 1, .. } })));
        for i in 0..3 {
            t.feed(1.0 + i as f64, hidden.clone(), 1);
        }
        assert!(t.current().is_none());
        // Same cards again (one misread), a level later: still stage 1.
        t.feed(10.0, r(Some(1), Some(2), None), 2);
        match t.feed(10.5, offer.clone(), 2) {
            Some(OfferEvent::Shown { offer }) => assert_eq!(offer.stage, 1),
            other => panic!("{other:?}"),
        }
        // Closed again, then different cards: the stage of the level now.
        for i in 0..3 {
            t.feed(11.0 + i as f64, hidden.clone(), 2);
        }
        let next = r(Some(7), Some(8), Some(9));
        t.feed(400.0, next.clone(), 2);
        match t.feed(400.5, next.clone(), 2) {
            Some(OfferEvent::Shown { offer }) => assert_eq!(offer.stage, 2),
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn one_recognised_card_is_not_an_offer() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        for i in 0..5 {
            assert_eq!(t.feed(i as f64, r(Some(1), None, None), 1), None);
        }
    }

    fn four(ids: [i64; 4]) -> OfferReading {
        OfferReading { slots: ids.map(Some).to_vec() }
    }

    /// A four-card offer (D-095) is tracked exactly like a three-card one, card by card.
    #[test]
    fn a_four_card_offer_is_shown_and_rerolled_like_any_other() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        t.feed(1.0, four([1, 2, 3, 4]), 1);
        match t.feed(1.5, four([1, 2, 3, 4]), 1) {
            Some(OfferEvent::Shown { offer }) => assert_eq!(offer.slots, [Some(1), Some(2), Some(3), Some(4)]),
            other => panic!("{other:?}"),
        }
        t.feed(2.0, four([1, 2, 3, 9]), 1);
        match t.feed(2.5, four([1, 2, 3, 9]), 1) {
            Some(OfferEvent::Changed { offer }) => assert_eq!(offer.slots[3], Some(9)),
            other => panic!("{other:?}"),
        }
        assert_eq!(t.seen_augments().len(), 5);
    }

    /// The number of cards never changes while an offer is up, so a reading with another count is
    /// a different offer: the open one closes and the new one opens on its own, with no slot carried
    /// from one to the other.
    #[test]
    fn a_change_in_card_count_is_a_new_offer_not_a_reroll() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        let three = r(Some(1), Some(2), Some(3));
        t.feed(1.0, three.clone(), 1);
        assert!(matches!(t.feed(1.5, three, 1), Some(OfferEvent::Shown { .. })));

        let mut events = Vec::new();
        for i in 0..6 {
            events.extend(t.feed(2.0 + i as f64, four([5, 6, 7, 8]), 1));
        }
        assert!(matches!(events.as_slice(), [OfferEvent::Closed { .. }, OfferEvent::Shown { .. }]), "{events:?}");
        assert_eq!(t.current().unwrap().slots, [Some(5), Some(6), Some(7), Some(8)]);
    }

    /// With no offer open, readings must agree `show_after` times before one is shown, and a
    /// reading of a different number of cards does not agree with the one before it.
    #[test]
    fn a_count_change_before_an_offer_shows_restarts_the_debounce() {
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        assert_eq!(t.feed(1.0, r(Some(1), Some(2), Some(3)), 1), None);
        assert_eq!(t.feed(1.1, four([5, 6, 7, 8]), 1), None, "one four-card reading is not two agreeing ones");
        let shown = t.feed(1.2, four([5, 6, 7, 8]), 1);
        assert!(matches!(&shown, Some(OfferEvent::Shown { offer }) if offer.slots.len() == 4), "{shown:?}");

        // And back: the four-card candidate does not count towards a three-card one either.
        let mut t = OfferTracker::new(OfferTrackerConfig::default());
        assert_eq!(t.feed(1.0, four([5, 6, 7, 8]), 1), None);
        assert_eq!(t.feed(1.1, r(Some(1), Some(2), Some(3)), 1), None);
        assert!(matches!(t.feed(1.2, r(Some(1), Some(2), Some(3)), 1), Some(OfferEvent::Shown { .. })));
    }

    /// A partial first reading is only merged into one of the same count.
    #[test]
    fn readings_of_different_counts_are_never_merged() {
        let merged = merge(r(Some(1), Some(2), Some(3)), OfferReading { slots: vec![None, Some(6), Some(7), Some(8)] });
        assert_eq!(merged.slots, [None, Some(6), Some(7), Some(8)]);
        assert!(!same_cards(&[Some(1), Some(2), Some(3)], &[Some(1), Some(2), Some(3), None]));
    }
}
