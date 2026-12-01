//! Reading the offered augment cards: three, or four (D-095).
//!
//! The pipeline is ordered by cost, and each stage only earns the next one:
//!
//! 1. **The reroll buttons** ([`crate::reroll`]) - a short strip under the cards, a few thousand
//!    pixels. They are present exactly while the cards are drawn, and nothing can cover them.
//! 2. **The "hide augments" button** ([`crate::button`]), only if no reroll was found. It stays on
//!    screen while the cards are hidden, so it answers "an offer is up but put away" - useful to
//!    know, and not the same question as stage 1.
//! 3. **The card area** - the expensive grab - only once one of those said there is something to
//!    look at. Card frames and title crops come from it.
//! 4. **OCR**, only when the title crops actually changed.
//!
//! So a tick during ordinary play costs two small captures and a handful of correlations, and the
//! card area is never read at all.
//!
//! A long title wraps onto a second line, and the recogniser reads one line at a time. So what is
//! cropped per card is a title *block* with room for every line a title can take, and
//! [`title_line_crops`] cuts it into the lines that have text on them before OCR.

use image::RgbaImage;
use mayhem_core::augments::OfferReading;
use mayhem_core::geometry::PixelRect;
use mayhem_core::layout::{AugmentLayout, TitleLines};
use serde::{Deserialize, Serialize};

use crate::button::{ButtonDetector, ButtonDetectorConfig, ButtonMatch};
use crate::capture::ScreenCapture;
use crate::frames::{FrameDetector, FrameDetectorConfig, FrameMatch};
use crate::imageops::{crop_rgba, resize_gray, to_gray};
use crate::matcher::{AugmentMatcher, NameMatch};
use crate::ocr::{OcrEngine, OcrText};
use crate::reroll::{RerollDetector, RerollDetectorConfig, RerollMatch};
use crate::VisionError;

/// Search margin around each predicted card, as a fraction of the client height.
const CARD_MARGIN: f32 = 0.01;
/// Search margin around the predicted "hide augments" button, same units.
const BUTTON_MARGIN: f32 = 0.01;
/// Search margin around each predicted reroll button, same units. Tighter than the others because
/// the reroll box was fitted to the pixel and a wider search only invites false matches.
const REROLL_MARGIN: f32 = 0.008;

/// Luma above which a pixel of a title crop counts as text: the title is near-white on the dark
/// card, and nothing else in the block is.
const TITLE_INK: u8 = 170;

/// The three detectors a scan needs, built once and reused.
pub struct CardDetectors {
    pub rerolls: RerollDetector,
    pub button: ButtonDetector,
    pub frames: FrameDetector,
}

impl CardDetectors {
    /// All three with their bundled templates.
    pub fn bundled(
        frames: FrameDetectorConfig,
        button: ButtonDetectorConfig,
        rerolls: RerollDetectorConfig,
    ) -> Result<Self, VisionError> {
        Ok(Self {
            rerolls: RerollDetector::bundled(rerolls)?,
            button: ButtonDetector::bundled(button)?,
            frames: FrameDetector::bundled(frames)?,
        })
    }
}

/// One look at the augment screen.
#[derive(Debug, Clone)]
pub struct CardScan {
    /// How many cards the offer has: 3, or 4 since late 2026 (D-095). It is the row whose reroll
    /// buttons, or failing those whose frames, were found, and every list below is that long. Three
    /// when nothing was found.
    pub count: usize,
    /// The reroll button under each card. Present exactly while the cards are drawn.
    pub rerolls: Vec<RerollMatch>,
    /// The "hide augments" button, which stays up even when the cards are put away.
    pub button: ButtonMatch,
    /// Card frames. All absent when the card area was not captured.
    pub frames: Vec<FrameMatch>,
    /// Title blocks, only when the cards are on screen. Each is the title band with the room above
    /// it that a wrapped title grows into; [`title_line_crops`] cuts it into lines.
    pub titles: Option<Vec<RgbaImage>>,
    /// The two value lines under each title, cropped with the titles. Only stat anvil cards have
    /// anything there; they are read only once the titles say the offer is an anvil.
    pub values: Option<Vec<[RgbaImage; 2]>>,
}

impl CardScan {
    pub fn absent() -> Self {
        Self::nothing(3)
    }

    /// Nothing found on a row of `count` cards.
    fn nothing(count: usize) -> Self {
        Self {
            count,
            rerolls: vec![RerollMatch::absent(); count],
            button: ButtonMatch::absent(),
            frames: vec![FrameMatch::absent(); count],
            titles: None,
            values: None,
        }
    }

    /// The cards are drawn, so there are titles to read and somewhere to put the overlay panels.
    ///
    /// **One of anything is enough.** An offer is all-or-nothing - the cards and their reroll
    /// buttons appear and vanish together - so a single reroll button or a single card frame proves
    /// all of them are there. Demanding more only loses offers, because whatever hides one card (a
    /// spell effect, the cursor, a champion portrait, the game's own tooltip) does not hide the
    /// rest.
    ///
    /// The two signals are independent on purpose. The rerolls cannot be covered by the tooltip but
    /// do vanish when the cards are hidden; the frames can be covered but are the cards themselves.
    /// Either one alone is enough to be sure.
    pub fn cards_on_screen(&self) -> bool {
        self.rerolls.iter().any(|r| r.present) || self.frames.iter().any(|f| f.present)
    }

    /// An offer is live, whether or not the cards are drawn: the player may have put them away with
    /// the "hide augments" button, which stays on screen when they do.
    pub fn augment_screen_open(&self) -> bool {
        self.cards_on_screen() || self.button.present
    }
}

/// Looks at the augment screen, cheapest question first. See the module docs for the order.
///
/// `force_cards` grabs the card area regardless of what the cheap stages said. The worker uses it
/// for an occasional sweep, so templates that stopped matching after a patch show up as cards found
/// with no buttons, rather than as an app that has silently gone blind.
///
/// The title band is the bottom line of the title, and the crop is grown upwards from it for the
/// lines above.
///
/// **How many cards** (D-095): a three-card row and a four-card row put their reroll buttons in
/// places that never overlap, so the reroll stage tries the three-card row first, exactly as it
/// always did, and the four-card row only when that found nothing. The row that answers is the
/// count. When no reroll answers, the card frames are asked the same question in the same order.
/// A row that does not fit the window is never tried (four cards on 5:4).
///
/// Without a [`ScanHint`] the four-card row is probed with its first box only; see the hint for
/// why one box is enough.
pub fn scan_cards(
    capture: &mut dyn ScreenCapture,
    client: &PixelRect,
    layout: &AugmentLayout,
    detectors: &CardDetectors,
    force_cards: bool,
) -> Result<CardScan, VisionError> {
    scan_cards_hinted(capture, client, layout, detectors, force_cards, ScanHint::default())
}

/// What the previous look saw, so this one checks the reroll row it expects in full and the others
/// with a single box each (D-095).
///
/// Outside an offer - nearly all of a game - every reroll box is a miss, and each miss is a full
/// correlation. Checking all seven boxes of both rows doubled the idle cost of a tick; one box of the
/// row that is not expected is enough, because an offer's reroll buttons are all up or all gone, and
/// [`probe`](Self::probe) turns which box that is over successive looks, so a cursor resting on one
/// button cannot hide the offer for more than a tick. Should the probe still miss, the "hide
/// augments" button is asked next and the card frames then find the row, as they always did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScanHint {
    /// How many cards the previous look found on screen, if it found any. That row is checked
    /// first and in full; without one, the three-card row is.
    pub expected: Option<usize>,
    /// A counter the caller advances on every look. It picks the box probed in each other row.
    pub probe: usize,
}

/// [`scan_cards`] with what the previous look saw. The worker calls this one.
pub fn scan_cards_hinted(
    capture: &mut dyn ScreenCapture,
    client: &PixelRect,
    layout: &AugmentLayout,
    detectors: &CardDetectors,
    force_cards: bool,
    hint: ScanHint,
) -> Result<CardScan, VisionError> {
    let counts = layout.counts_that_fit(client);
    let rows = scan_rerolls(capture, client, layout, &detectors.rerolls, &reroll_plan(&counts, hint))?;
    let hit = rows.iter().find(|(_, row)| row.iter().any(|r| r.present)).map(|(n, _)| *n);
    let row_of = |n: usize| {
        rows.iter().find(|(m, _)| *m == n).map(|(_, row)| row.clone()).unwrap_or_else(|| vec![RerollMatch::absent(); n])
    };
    // The hide button only answers a question the rerolls left open, so skip it when they didn't.
    let button =
        if hit.is_some() { ButtonMatch::absent() } else { scan_button(capture, client, layout, &detectors.button)? };

    if hit.is_none() && !button.present && !force_cards {
        return Ok(CardScan { rerolls: row_of(3), button, ..CardScan::absent() });
    }
    let mut scan = scan_card_area(capture, client, layout, &detectors.frames, &counts, hit)?;
    scan.rerolls = row_of(scan.count);
    scan.button = button;
    // The frames alone decided whether to crop; re-apply the rule with the rerolls in hand.
    if !scan.cards_on_screen() {
        scan.titles = None;
        scan.values = None;
    }
    Ok(scan)
}

/// Which reroll boxes stage one checks: for each row, in the order tried, the indices of its boxes.
///
/// The expected row (the hint's, or else the first that fits, three cards) is checked in full; the
/// others with the one box the probe counter points at.
fn reroll_plan(counts: &[usize], hint: ScanHint) -> Vec<(usize, Vec<usize>)> {
    let first = hint.expected.filter(|n| counts.contains(n)).or(counts.first().copied());
    let Some(first) = first else { return Vec::new() };
    let mut plan = vec![(first, (0..first).collect())];
    plan.extend(counts.iter().filter(|&&n| n != first).map(|&n| (n, vec![hint.probe % n])));
    plan
}

/// Stage one: are the cards drawn, and how many are there? One capture of a strip holding every
/// box in `plan`, then one correlation per box.
///
/// A row's search stops at its first button found, since one reroll means all the cards are up, and
/// the rows after a row with a hit are not tried. Returns each row tried with what it found, in the
/// order tried; a box that was not checked reads as absent.
fn scan_rerolls(
    capture: &mut dyn ScreenCapture,
    client: &PixelRect,
    layout: &AugmentLayout,
    detector: &RerollDetector,
    plan: &[(usize, Vec<usize>)],
) -> Result<Vec<(usize, Vec<RerollMatch>)>, VisionError> {
    let margin = (client.height as f32 * REROLL_MARGIN).round() as i32;
    let grow = |b: &PixelRect| {
        PixelRect::new(b.x - margin, b.y - margin, b.width + 2 * margin as u32, b.height + 2 * margin as u32)
    };
    // A window small enough to clip a box is a window that box cannot be judged from; it is left
    // out rather than costing the other row its look.
    let inside = |b: &PixelRect| grow(b).intersect(client) == Some(grow(b));
    let rows: Vec<(usize, Vec<(usize, PixelRect)>)> = plan
        .iter()
        .map(|(n, boxes)| {
            (*n, boxes.iter().map(|&i| (i, layout.reroll(client, *n, i))).filter(|(_, b)| inside(b)).collect())
        })
        .collect();
    let bounds = rows.iter().flat_map(|(_, boxes)| boxes.iter().map(|(_, b)| grow(b))).reduce(|a, b| a.union(&b));
    let Some(bounds) = bounds else {
        return Ok(Vec::new());
    };
    let grab = capture.capture(&bounds)?;

    let mut out = Vec::with_capacity(rows.len());
    for (n, boxes) in rows {
        let mut row = vec![RerollMatch::absent(); n];
        let mut hit = false;
        for (i, b) in boxes {
            let Some(region) = crop_rgba(&grab, &grow(&b).relative_to(&bounds)) else { continue };
            row[i] = detector.detect(&region, b.width, b.height);
            if row[i].present {
                hit = true;
                break;
            }
        }
        out.push((n, row));
        if hit {
            break;
        }
    }
    Ok(out)
}

/// Stage two: is an offer up with the cards put away?
fn scan_button(
    capture: &mut dyn ScreenCapture,
    client: &PixelRect,
    layout: &AugmentLayout,
    detector: &ButtonDetector,
) -> Result<ButtonMatch, VisionError> {
    let margin = (client.height as f32 * BUTTON_MARGIN).round() as i32;
    let b = layout.button(client);
    let grown = PixelRect::new(b.x - margin, b.y - margin, b.width + 2 * margin as u32, b.height + 2 * margin as u32);
    // A window small enough to clip the button box is a window we cannot judge from.
    let Some(bounds) = grown.intersect(client).filter(|r| *r == grown) else {
        return Ok(ButtonMatch::absent());
    };
    let grab = capture.capture(&bounds)?;
    Ok(detector.detect(&grab, b.width, b.height))
}

/// Stage three: grabs the card area once, checks the card frames, and crops the title bands from
/// the same grab.
///
/// `count` is the row the rerolls found, when they found one; only that row is captured and
/// checked. Without it every row in `counts` is captured in the one grab and checked in order, and
/// the first with a frame is the count.
fn scan_card_area(
    capture: &mut dyn ScreenCapture,
    client: &PixelRect,
    layout: &AugmentLayout,
    detector: &FrameDetector,
    counts: &[usize],
    count: Option<usize>,
) -> Result<CardScan, VisionError> {
    let rows: Vec<usize> = count.map_or_else(|| counts.to_vec(), |n| vec![n]);
    let margin = (client.height as f32 * CARD_MARGIN).round() as i32;
    let grow = |c: &PixelRect| {
        PixelRect::new(c.x - margin, c.y - margin, c.width + 2 * margin as u32, c.height + 2 * margin as u32)
    };
    // A wrapped title keeps its last line in the band and stacks the others above it.
    let lines = layout.title_lines();
    let block = |t: &PixelRect| {
        let rise = lines.rise(t.height);
        PixelRect::new(t.x, t.y - rise as i32, t.width, t.height + rise)
    };
    let bounds = rows
        .iter()
        .flat_map(|&n| {
            let cards = layout.cards(client, n).into_iter().map(|c| grow(&c));
            cards.chain(layout.titles(client, n).into_iter().map(|t| block(&t)))
        })
        .reduce(|a, b| a.union(&b))
        .ok_or(VisionError::RegionOutOfBounds)?;
    let bounds = bounds.intersect(client).ok_or(VisionError::RegionOutOfBounds)?;
    let grab = capture.capture(&bounds)?;

    let mut unseen = None;
    for &n in &rows {
        // An outer card can sit closer to the window edge than the search margin (four cards on
        // 4:3), so the search box is clipped to the window rather than given up on: the card itself
        // fits, and only the offsets past the edge are lost.
        let frames: Vec<FrameMatch> = layout
            .cards(client, n)
            .iter()
            .map(|c| {
                grow(c)
                    .intersect(client)
                    .and_then(|r| crop_rgba(&grab, &r.relative_to(&bounds)))
                    .map(|region| detector.detect(&region, c.width, c.height, margin as u32))
                    .unwrap_or_else(FrameMatch::absent)
            })
            .collect();
        if !frames.iter().any(|f| f.present) {
            // Keep the first row's scores for the settings screen, in case no row has a card.
            unseen.get_or_insert(CardScan { frames, ..CardScan::nothing(n) });
            continue;
        }
        let mut scan = CardScan { frames, ..CardScan::nothing(n) };
        // Crop the titles whenever there is any sign of a card; `scan_cards` decides for real.
        let crop = |r: &PixelRect| crop_rgba(&grab, &r.relative_to(&bounds));
        scan.titles = layout.titles(client, n).iter().map(|t| crop(&block(t))).collect();
        // The value lines are inside the cards, so inside the grab. Cropping them is a copy of a
        // few thousand pixels; reading them waits until the titles say this is an anvil.
        scan.values = (0..n)
            .map(|i| {
                let [a, b] = layout.values(client, n, i);
                Some([crop(&a)?, crop(&b)?])
            })
            .collect();
        return Ok(scan);
    }
    Ok(unseen.unwrap_or_else(CardScan::absent))
}

/// The result of one pass, with the raw text kept for the settings screen.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OfferRead {
    pub reading: OfferReading,
    /// One per card, left to right.
    pub texts: Vec<String>,
    pub matches: Vec<Option<NameMatch>>,
}

/// Cuts a title block into the lines that have text on them, top line first.
///
/// The lines are *placed*, not searched for. A wrapped title keeps its last line where a one-line
/// title is and stacks the others above it at a fixed pitch, so each line's band is known in
/// advance; finding lines by the gaps between them would have two or three pixels to go on at
/// 768p, where a descender above nearly meets an accent below.
///
/// The bottom band is always returned, so a block with nothing recognisable in it is read exactly
/// as the single title band used to be. A band above it is returned only if it has text, and only
/// if the band below it did: a title has no blank line in the middle.
pub fn title_line_crops(block: &RgbaImage, lines: TitleLines) -> Vec<RgbaImage> {
    let mut out = Vec::new();
    for k in 0..lines.max.max(1) {
        let (top, height) = lines.band(block.height(), k);
        let Some(crop) = crop_rgba(block, &PixelRect::new(0, top as i32, block.width(), height)) else { break };
        if k > 0 && !has_text(&crop) {
            break;
        }
        out.push(crop);
    }
    out.reverse();
    out
}

/// Whether a line band holds a line of text.
///
/// Only the middle of the band is looked at, where the body of every letter is. The rows at its
/// edges belong as much to the neighbouring lines: the descenders of the line above and the accents
/// of the line below reach into them, and must not make an empty band look written on.
fn has_text(band: &RgbaImage) -> bool {
    let gray = to_gray(band);
    let rows = (gray.height() as f32 * 0.2).round() as u32..(gray.height() as f32 * 0.8).round() as u32;
    let ink = rows
        .flat_map(|y| (0..gray.width()).map(move |x| (x, y)))
        .filter(|&(x, y)| gray.get_pixel(x, y).0[0] > TITLE_INK)
        .count();
    // A single short word is several times this; a stray highlight is not.
    ink >= band.height() as usize
}

/// OCR the title blocks, one per card, and match them against the augment vocabulary.
///
/// Each block is cut into its lines first (`lines` says how they are stacked), every line of every
/// card is recognised in one batch, and a card's lines are joined back into its title. A line is
/// never matched on its own: the last line of one name can be the whole of another.
///
/// No rarity is passed in: the matched *names* carry their own tier, so nothing has to be inferred
/// from a frame colour that the Prismatic glow makes unreliable.
pub fn read_offer(
    engine: &dyn OcrEngine,
    matcher: &AugmentMatcher,
    blocks: &[RgbaImage],
    lines: TitleLines,
) -> Result<OfferRead, VisionError> {
    let per_card: Vec<Vec<RgbaImage>> = blocks.iter().map(|b| title_line_crops(b, lines)).collect();
    let counts: Vec<usize> = per_card.iter().map(Vec::len).collect();
    let crops: Vec<RgbaImage> = per_card.into_iter().flatten().collect();
    let mut recognised = engine.recognize_all(&crops)?.into_iter();
    let texts: Vec<String> = counts
        .iter()
        .map(|&n| {
            let read: Vec<String> =
                recognised.by_ref().take(n).flat_map(|t: OcrText| t.lines).filter(|l| !l.trim().is_empty()).collect();
            read.join(" ")
        })
        .collect();
    let matches = matcher.match_offer(&texts);
    let reading = OfferReading { slots: matches.iter().map(|m| m.map(|m| m.id)).collect() };
    Ok(OfferRead { reading, texts, matches })
}

/// A tiny greyscale thumbnail of each title block. When none has changed since the last OCR pass,
/// the previous result still stands and OCR is skipped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Fingerprint(Vec<u8>);

impl Fingerprint {
    const W: u32 = 32;
    const H: u32 = 8;
    /// Horizontal stripes per block, each compared on its own.
    const STRIPES: u32 = 3;
    const PER_STRIPE: usize = (Self::W * Self::H) as usize;

    /// A different number of blocks gives a different length, which [`distance`](Self::distance)
    /// reads as a full change.
    pub fn of(blocks: &[RgbaImage]) -> Self {
        let mut v = Vec::with_capacity(Self::PER_STRIPE * (Self::STRIPES as usize) * blocks.len());
        for block in blocks {
            v.extend_from_slice(resize_gray(&to_gray(block), Self::W, Self::H * Self::STRIPES).as_raw());
        }
        Self(v)
    }

    /// The largest mean absolute difference of any one stripe of any one card, 0..255.
    ///
    /// Per card, not over the whole offer: a reroll replaces one title of three or four, so averaged
    /// across all of them its difference is diluted threefold or more and could fall under the change threshold. The
    /// reroll then went unnoticed until the periodic re-read came round, which is what made a
    /// rerolled augment take seconds to refresh.
    ///
    /// Per stripe for the same reason: a block has room for three lines and most titles fill one,
    /// so a changed one-line title averaged over its whole block is diluted threefold again.
    pub fn distance(&self, other: &Fingerprint) -> f32 {
        if self.0.len() != other.0.len() || self.0.is_empty() {
            return 255.0;
        }
        self.0
            .chunks(Self::PER_STRIPE)
            .zip(other.0.chunks(Self::PER_STRIPE))
            .map(|(a, b)| {
                let sum: u64 = a.iter().zip(b).map(|(a, b)| a.abs_diff(*b) as u64).sum();
                sum as f32 / a.len() as f32
            })
            .fold(0.0, f32::max)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::StillCapture;
    use crate::frames::tests::{load, ALL_OFFER_SCREENS, FOUR_CARD_SCREEN, SCREENS};
    use crate::matcher::{AugmentName, MatcherConfig};
    use crate::ocr::ScriptedOcr;
    use image::Rgba;

    fn detectors() -> CardDetectors {
        CardDetectors::bundled(Default::default(), Default::default(), Default::default()).unwrap()
    }

    /// Counts what the pipeline actually reads off the screen, so the staged scan's cost can be
    /// asserted rather than assumed.
    struct CountingCapture {
        inner: StillCapture,
        grabs: Vec<PixelRect>,
    }

    impl ScreenCapture for CountingCapture {
        fn game_client_rect(&mut self) -> Result<PixelRect, VisionError> {
            self.inner.game_client_rect()
        }
        fn capture(&mut self, rect: &PixelRect) -> Result<RgbaImage, VisionError> {
            self.grabs.push(*rect);
            self.inner.capture(rect)
        }
    }

    fn counting(frame: RgbaImage) -> CountingCapture {
        CountingCapture { inner: StillCapture { frame }, grabs: Vec::new() }
    }

    fn blank() -> RgbaImage {
        RgbaImage::from_pixel(1920, 1080, Rgba([30, 50, 60, 255]))
    }

    #[test]
    fn reads_and_matches_three_cards() {
        let matcher = AugmentMatcher::new(
            MatcherConfig::default(),
            &[
                AugmentName { id: 1, name: "Back To Basics".into(), rarity: "kPrismatic".into() },
                AugmentName { id: 2, name: "Draw Your Sword".into(), rarity: "kPrismatic".into() },
                AugmentName { id: 3, name: "DropBear".into(), rarity: "kPrismatic".into() },
            ],
        );
        let ocr = ScriptedOcr::new(["BACK TO\nBASICS", "", "Drop Bear"]);
        let crops = [RgbaImage::new(40, 10), RgbaImage::new(40, 10), RgbaImage::new(40, 10)];
        let read = read_offer(&ocr, &matcher, &crops, AugmentLayout::default().title_lines()).unwrap();
        assert_eq!(read.reading.slots, [Some(1), None, Some(3)]);
        assert_eq!(read.texts[0], "BACK TO BASICS");
    }

    /// A title block of `lines` bands with white bars drawn across the given lines (0 = bottom).
    fn block_with_text(lines: TitleLines, written: &[u32]) -> RgbaImage {
        let band = 30;
        let height = band + lines.rise(band);
        let mut block = RgbaImage::from_pixel(240, height, Rgba([10, 30, 34, 255]));
        for &k in written {
            let (top, h) = lines.band(height, k);
            for y in top + h / 3..top + 2 * h / 3 {
                for x in 60..180 {
                    block.put_pixel(x, y, Rgba([240, 240, 240, 255]));
                }
            }
        }
        block
    }

    #[test]
    fn a_block_is_cut_into_the_lines_that_have_text() {
        let lines = AugmentLayout::default().title_lines();
        let count = |written: &[u32]| title_line_crops(&block_with_text(lines, written), lines).len();
        assert_eq!(count(&[0]), 1);
        assert_eq!(count(&[0, 1]), 2);
        assert_eq!(count(&[0, 1, 2]), 3);
        // The bottom band is read whatever is in it, as the single title band always was.
        assert_eq!(count(&[]), 1);
        // No blank line in the middle of a title: something two lines up is not part of it.
        assert_eq!(count(&[0, 2]), 1);
        // Each crop is one band.
        let crops = title_line_crops(&block_with_text(lines, &[0, 1]), lines);
        assert!(crops.iter().all(|c| c.dimensions() == (240, 30)));
        // A block that is a single band is never cut.
        assert_eq!(title_line_crops(&RgbaImage::new(240, 30), TitleLines::SINGLE).len(), 1);
    }

    /// One OCR call per line, top to bottom, card by card; a card's lines become one title.
    #[test]
    fn a_wrapped_title_is_read_line_by_line_and_joined() {
        let lines = AugmentLayout::default().title_lines();
        let n = |id, name: &str| AugmentName { id, name: name.into(), rarity: "kSilver".into() };
        let matcher = AugmentMatcher::new(
            MatcherConfig::default(),
            &[n(1, "Gros cerveau"), n(2, "Expertise en omnivampirisme"), n(3, "Machine à rétrécir")],
        );
        let blocks = [block_with_text(lines, &[0]), block_with_text(lines, &[0, 1]), block_with_text(lines, &[0])];
        let ocr = ScriptedOcr::new(["Gros cerveau", "Expertise en", "omnivampirisme", "Machine a retrecir"]);
        let read = read_offer(&ocr, &matcher, &blocks, lines).unwrap();
        assert_eq!(read.texts[1], "Expertise en omnivampirisme");
        assert_eq!(read.reading.slots, [Some(1), Some(2), Some(3)]);
    }

    /// Something bright above a one-line title (the cursor, say) is read as a line of rubbish, or
    /// as nothing. Either way the title under it is still named.
    #[test]
    fn rubbish_above_a_one_line_title_does_not_lose_it() {
        let lines = AugmentLayout::default().title_lines();
        let n = |id, name: &str| AugmentName { id, name: name.into(), rarity: "kSilver".into() };
        let matcher = AugmentMatcher::new(
            MatcherConfig::default(),
            &[n(1, "Gros cerveau"), n(2, "Vampirisme"), n(3, "Machine à rétrécir")],
        );
        let blocks = [block_with_text(lines, &[0, 1]), block_with_text(lines, &[0, 1]), block_with_text(lines, &[0])];
        let ocr = ScriptedOcr::new(["k/7", "Gros cerveau", "", "Vampirisme", "Machine a retrecir"]);
        let read = read_offer(&ocr, &matcher, &blocks, lines).unwrap();
        assert_eq!(read.reading.slots, [Some(1), Some(2), Some(3)]);
        assert_eq!(read.texts[1], "Vampirisme");
    }

    /// The whole pipeline on every real offer we have: rerolls found, cards called on screen, and
    /// title crops taken that hold their text without clipping it.
    #[test]
    fn scans_every_real_screenshot_into_title_crops() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        for (name, bytes) in ALL_OFFER_SCREENS {
            let mut cap = counting(load(bytes));
            let client = cap.game_client_rect().unwrap();
            let scan = scan_cards(&mut cap, &client, &layout, &detectors, false).unwrap();
            assert!(scan.rerolls.iter().any(|r| r.present), "{name}: no reroll found");
            assert_eq!(scan.count, 3, "{name}: a three-card offer read as {} cards", scan.count);
            assert!(scan.cards_on_screen(), "{name}");
            assert!(scan.augment_screen_open(), "{name}");
            // Two grabs: the reroll strip, then the card area. The hide button is never consulted,
            // because the rerolls already answered the question it exists to answer.
            assert_eq!(cap.grabs.len(), 2, "{name}: reroll strip then card area");

            let titles = scan.titles.expect("title crops when cards are on screen");
            for (i, t) in titles.iter().enumerate() {
                // Every title in these screenshots is one line, so one line is what the block must
                // be cut into: nothing else on the card may pass for a line above it.
                let lines = title_line_crops(t, layout.title_lines());
                assert_eq!(lines.len(), 1, "{name} card {i}: a one-line title cut into {} lines", lines.len());
                // The title is light text on the dark card: the crop must contain some, and the
                // text must not be cut by the crop's top or bottom edge.
                let gray = to_gray(&lines[0]);
                let bright_rows: Vec<u32> = (0..gray.height())
                    .filter(|&y| (0..gray.width()).any(|x| gray.get_pixel(x, y).0[0] > 170))
                    .collect();
                assert!(bright_rows.len() >= 3, "{name} card {i}: no title text in the crop");
                assert!(
                    *bright_rows.first().unwrap() > 0 && *bright_rows.last().unwrap() < gray.height() - 1,
                    "{name} card {i}: title touches the crop edge"
                );
            }
        }
    }

    #[test]
    fn a_frame_without_cards_yields_no_titles() {
        let detectors = detectors();
        let mut cap = StillCapture { frame: blank() };
        let client = cap.game_client_rect().unwrap();
        let scan = scan_cards(&mut cap, &client, &AugmentLayout::default(), &detectors, false).unwrap();
        assert!(!scan.cards_on_screen());
        assert!(!scan.augment_screen_open());
        assert!(scan.titles.is_none());
    }

    /// Outside an augment offer - which is nearly all of a game - the scan must read the reroll
    /// strip and the hide-augments button and stop. Capturing and correlating the card area every
    /// tick was the old cost, and the staged scan exists to remove it.
    #[test]
    fn without_any_button_the_card_area_is_never_captured() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let mut cap = counting(blank());
        let client = cap.game_client_rect().unwrap();
        let scan = scan_cards(&mut cap, &client, &layout, &detectors, false).unwrap();

        assert!(!scan.augment_screen_open());
        assert_eq!(cap.grabs.len(), 2, "grabbed more than the two small boxes: {:?}", cap.grabs);
        let area = |r: &PixelRect| r.width as u64 * r.height as u64;
        let cheap: u64 = cap.grabs.iter().map(area).sum();
        let cards = layout.cards(&client, 3).iter().copied().reduce(|a, b| a.union(&b)).unwrap();
        assert!(cheap * 4 < area(&cards), "cheap path {cheap} px against a card area of {} px", area(&cards));

        // The sweep is the deliberate exception: it looks at the cards without any button.
        let mut cap = counting(blank());
        scan_cards(&mut cap, &client, &layout, &detectors, true).unwrap();
        assert_eq!(cap.grabs.len(), 3, "the sweep should grab the card area too");
    }

    /// The tooltip case that sank the hide-augments button as the gate: the player hovers a card,
    /// the game draws a tooltip over the button, and the cards are plainly still there. The rerolls
    /// sit below the tooltip and carry the scan on their own.
    #[test]
    fn a_tooltip_over_the_hide_button_does_not_hide_the_offer() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        for (name, bytes) in SCREENS {
            let mut frame = load(bytes);
            let client = PixelRect::new(0, 0, frame.width(), frame.height());
            // Paint over the hide-augments button, and over the lower half of the cards, which is
            // how far a long tooltip reaches.
            let b = layout.button(&client);
            let cards = layout.cards(&client, 3);
            let covered = [
                b,
                PixelRect::new(
                    cards[0].x,
                    cards[0].y + (cards[0].height as f32 * 0.45) as i32,
                    (cards[2].x + cards[2].width as i32 - cards[0].x) as u32,
                    cards[0].height / 2,
                ),
            ];
            for r in covered {
                for y in r.y.max(0) as u32..((r.y + r.height as i32) as u32).min(frame.height()) {
                    for x in r.x.max(0) as u32..((r.x + r.width as i32) as u32).min(frame.width()) {
                        frame.put_pixel(x, y, Rgba([20, 22, 28, 255]));
                    }
                }
            }
            let mut cap = StillCapture { frame };
            let scan = scan_cards(&mut cap, &client, &layout, &detectors, false).unwrap();
            assert!(!scan.button.present, "{name}: the painted-over button should not match");
            assert!(scan.rerolls.iter().any(|r| r.present), "{name}: rerolls carry the scan");
            assert!(scan.cards_on_screen(), "{name}");
            assert!(scan.titles.is_some(), "{name}");
        }
    }

    /// One of anything is enough, and neither signal needs the other.
    #[test]
    fn one_reroll_or_one_frame_is_enough() {
        use crate::frames::FrameMatch;
        let card = FrameMatch { present: true, score: 0.7, ..FrameMatch::absent() };
        let reroll = RerollMatch { score: 0.9, present: true, spent: false };
        let scan = |rerolls: usize, frames: usize, button: bool| CardScan {
            count: 3,
            rerolls: (0..3).map(|i| if i < rerolls { reroll } else { RerollMatch::absent() }).collect(),
            frames: (0..3).map(|i| if i < frames { card } else { FrameMatch::absent() }).collect(),
            button: ButtonMatch { score: if button { 0.9 } else { 0.1 }, present: button },
            titles: None,
            values: None,
        };
        assert!(scan(1, 0, false).cards_on_screen(), "one reroll, no frames");
        assert!(scan(0, 1, false).cards_on_screen(), "one frame, no rerolls");
        assert!(!scan(0, 0, false).cards_on_screen());

        // The hide button alone means an offer is up with the cards put away: worth knowing, but
        // there is nothing on screen to draw a panel on.
        assert!(!scan(0, 0, true).cards_on_screen());
        assert!(scan(0, 0, true).augment_screen_open());
        assert!(scan(1, 0, false).augment_screen_open(), "cards up implies an offer is up");
    }

    #[test]
    fn fingerprint_detects_change() {
        let a = [RgbaImage::new(40, 10), RgbaImage::new(40, 10), RgbaImage::new(40, 10)];
        let mut b = a.clone();
        for p in b[1].pixels_mut() {
            *p = Rgba([255, 255, 255, 255]);
        }
        assert_eq!(Fingerprint::of(&a).distance(&Fingerprint::of(&a)), 0.0);
        // One card of three changing must register at full strength, not a third of it.
        assert_eq!(Fingerprint::of(&a).distance(&Fingerprint::of(&b)), 255.0);
    }

    /// A reroll: one real title crop swapped for a different one, the other two untouched.
    #[test]
    fn one_rerolled_card_is_seen_as_a_change() {
        use crate::capture::StillCapture;
        use crate::frames::tests::load;
        let detectors = CardDetectors::bundled(Default::default(), Default::default(), Default::default()).unwrap();
        let mut cap = StillCapture { frame: load(crate::frames::tests::SCREENS[3].1) };
        let client = cap.game_client_rect().unwrap();
        let titles = scan_cards(&mut cap, &client, &AugmentLayout::default(), &detectors, false)
            .unwrap()
            .titles
            .expect("cards on screen");
        // "Vulnerability" in slot 1 replaced by the "Combusting Interest" crop.
        let mut rerolled = titles.clone();
        rerolled[1] = titles[2].clone();
        let moved = Fingerprint::of(&titles).distance(&Fingerprint::of(&rerolled));
        assert!(moved > 4.0, "a rerolled card moved the fingerprint by only {moved}");
    }

    /// The first four-card offer (D-095): the four-card row's rerolls answer, after the three-card
    /// row found nothing, and four title blocks come out holding their one-line titles. The quest
    /// badges on the first two cards are far above the title block and add no line to it.
    #[test]
    fn a_four_card_offer_is_scanned_as_four_cards() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let mut cap = counting(load(FOUR_CARD_SCREEN.1));
        let client = cap.game_client_rect().unwrap();
        let scan = scan_cards(&mut cap, &client, &layout, &detectors, false).unwrap();

        assert_eq!(scan.count, 4);
        assert_eq!(scan.rerolls.len(), 4);
        println!("rerolls {:?}", scan.rerolls.iter().map(|r| r.score).collect::<Vec<_>>());
        assert!(scan.rerolls[0].present, "the first reroll of the row answers: {:?}", scan.rerolls);
        assert!(scan.frames.iter().all(|f| f.present), "{:?}", scan.frames);
        // Still two grabs: one strip for both rows of rerolls, then the four-card area.
        assert_eq!(cap.grabs.len(), 2, "{:?}", cap.grabs);
        let titles = scan.titles.expect("title crops");
        assert_eq!(titles.len(), 4);
        for (i, t) in titles.iter().enumerate() {
            let lines = title_line_crops(t, layout.title_lines());
            assert_eq!(lines.len(), 1, "card {i}: a one-line title cut into {} lines", lines.len());
        }
        assert_eq!(scan.values.map(|v| v.len()), Some(4));
    }

    /// With the rerolls painted over, the frames alone find the four-card row, again only after the
    /// three-card row found nothing.
    #[test]
    fn without_rerolls_the_frames_tell_four_cards_from_three() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let mut frame = load(FOUR_CARD_SCREEN.1);
        let client = PixelRect::new(0, 0, frame.width(), frame.height());
        for r in layout.rerolls(&client, 4).into_iter().chain(layout.rerolls(&client, 3)) {
            for y in r.y as u32 - 12..r.y as u32 + r.height + 12 {
                for x in r.x as u32 - 12..r.x as u32 + r.width + 12 {
                    frame.put_pixel(x, y, Rgba([12, 14, 18, 255]));
                }
            }
        }
        let mut cap = StillCapture { frame };
        let scan = scan_cards(&mut cap, &client, &layout, &detectors, true).unwrap();
        assert!(!scan.rerolls.iter().any(|r| r.present), "{:?}", scan.rerolls);
        assert_eq!(scan.count, 4);
        assert_eq!(scan.rerolls.len(), 4, "the rerolls reported are the four-card row's");
        assert_eq!(scan.titles.map(|t| t.len()), Some(4));
    }

    /// A 5:4 window cannot hold four cards where they were measured, so the four-card row is never
    /// looked for there: a three-card offer still reads, and nothing is captured outside the window.
    #[test]
    fn a_window_too_narrow_for_four_cards_only_looks_for_three() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let (name, bytes) = crate::frames::tests::REROLL_SCREENS[0];
        assert!(name.starts_with("1280x1024"));
        let mut cap = counting(load(bytes));
        let client = cap.game_client_rect().unwrap();
        assert_eq!(layout.counts_that_fit(&client), [3]);
        let scan = scan_cards(&mut cap, &client, &layout, &detectors, false).unwrap();
        assert_eq!(scan.count, 3);
        assert!(scan.cards_on_screen());
        assert!(cap.grabs.iter().all(|g| g.intersect(&client) == Some(*g)), "{:?}", cap.grabs);
    }

    /// Idle, a look checks the three-card row and one box of the four-card row, so it costs one
    /// correlation more than before four-card offers existed, not four more. During an offer the
    /// row on screen comes first and in full.
    #[test]
    fn the_unexpected_row_costs_one_box() {
        let plan = |expected, probe| reroll_plan(&[3, 4], ScanHint { expected, probe });
        assert_eq!(plan(None, 0), [(3, vec![0, 1, 2]), (4, vec![0])]);
        assert_eq!(plan(None, 6), [(3, vec![0, 1, 2]), (4, vec![2])], "the probe turns over the boxes");
        assert_eq!(plan(Some(3), 1), [(3, vec![0, 1, 2]), (4, vec![1])]);
        assert_eq!(plan(Some(4), 4), [(4, vec![0, 1, 2, 3]), (3, vec![1])]);
        // A count that does not fit (four on 5:4) is neither expected nor probed.
        assert_eq!(reroll_plan(&[3], ScanHint { expected: Some(4), probe: 3 }), [(3, vec![0, 1, 2])]);
        assert!(reroll_plan(&[], ScanHint::default()).is_empty());
    }

    /// Whichever box of the four-card row the probe lands on, an idle look finds the offer, and the
    /// strip it grabs holds the three-card row and that one box only.
    #[test]
    fn an_idle_look_finds_four_cards_from_any_probed_box() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let frame = load(FOUR_CARD_SCREEN.1);
        let client = PixelRect::new(0, 0, frame.width(), frame.height());
        let margin = (client.height as f32 * REROLL_MARGIN).round() as i32;
        let grow = |b: PixelRect| {
            PixelRect::new(b.x - margin, b.y - margin, b.width + 2 * margin as u32, b.height + 2 * margin as u32)
        };
        let three = layout.rerolls(&client, 3).into_iter().map(grow).reduce(|a, b| a.union(&b)).unwrap();
        for probe in 0..4 {
            let mut cap = counting(frame.clone());
            let hint = ScanHint { expected: None, probe };
            let scan = scan_cards_hinted(&mut cap, &client, &layout, &detectors, false, hint).unwrap();
            assert_eq!(scan.count, 4, "probe {probe}");
            assert!(scan.rerolls[probe].present, "probe {probe}: {:?}", scan.rerolls);
            assert_eq!(scan.titles.map(|t| t.len()), Some(4));
            assert_eq!(cap.grabs[0], three.union(&grow(layout.reroll(&client, 4, probe))), "probe {probe}");
        }
    }

    /// With the four-card row expected, a three-card offer is still found by its probe.
    #[test]
    fn an_expected_four_card_row_does_not_hide_three_cards() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let (_, bytes) = crate::frames::tests::REROLL_SCREENS.iter().find(|(n, _)| n.starts_with("1920x1080")).unwrap();
        let frame = load(bytes);
        let client = PixelRect::new(0, 0, frame.width(), frame.height());
        for probe in 0..3 {
            let mut cap = StillCapture { frame: frame.clone() };
            let hint = ScanHint { expected: Some(4), probe };
            let scan = scan_cards_hinted(&mut cap, &client, &layout, &detectors, false, hint).unwrap();
            assert_eq!(scan.count, 3, "probe {probe}");
            assert!(scan.cards_on_screen());
        }
    }

    /// On 4:3 the outer cards of a four-card row sit closer to the window edge than the search
    /// margin. Their search box is clipped to the window, so they are still matched. The window is
    /// simulated from the real four-card capture: its middle 4:3, scaled to 1024x768 and 1280x960.
    #[test]
    fn the_outer_cards_of_four_are_matched_on_4_3() {
        let detectors = detectors();
        let layout = AugmentLayout::default();
        let full = load(FOUR_CARD_SCREEN.1);
        let w = full.height() * 4 / 3;
        let middle = crop_rgba(&full, &PixelRect::new(((full.width() - w) / 2) as i32, 0, w, full.height())).unwrap();
        for (width, height) in [(1024, 768), (1280, 960)] {
            let frame = image::imageops::resize(&middle, width, height, image::imageops::FilterType::Triangle);
            let client = PixelRect::new(0, 0, width, height);
            assert!(layout.fits(&client, 4), "{width}x{height}");
            // Rerolls painted over, so the frames have to find the row on their own.
            let mut frame = frame;
            for r in layout.rerolls(&client, 4).into_iter().chain(layout.rerolls(&client, 3)) {
                for y in r.y.max(0) as u32..(r.y as u32 + r.height + 6).min(height) {
                    for x in (r.x - 6).max(0) as u32..(r.x as u32 + r.width + 6).min(width) {
                        frame.put_pixel(x, y, Rgba([12, 14, 18, 255]));
                    }
                }
            }
            let mut cap = StillCapture { frame };
            let scan = scan_cards(&mut cap, &client, &layout, &detectors, true).unwrap();
            let scores: Vec<f32> = scan.frames.iter().map(|f| f.score).collect();
            println!("{width}x{height}: {scores:?}");
            assert_eq!(scan.count, 4, "{width}x{height}: {scores:?}");
            assert!(scan.frames.iter().all(|f| f.present), "{width}x{height}: {scores:?}");
        }
    }

    /// Four titles read and matched, one per card.
    #[test]
    fn reads_and_matches_four_cards() {
        let n = |id, name: &str| AugmentName { id, name: name.into(), rarity: "kPrismatic".into() };
        let matcher = AugmentMatcher::new(
            MatcherConfig::default(),
            &[n(1, "Urf's Champion"), n(2, "Bouncing Bees"), n(3, "Blade Waltz"), n(4, "Titan's Resolve")],
        );
        let ocr = ScriptedOcr::new(["Urf's Champion", "Bouncing Bees", "Blade Waltz", "Titan's Resolve"]);
        let crops = vec![RgbaImage::new(40, 10); 4];
        let read = read_offer(&ocr, &matcher, &crops, TitleLines::SINGLE).unwrap();
        assert_eq!(read.reading.slots, [Some(1), Some(2), Some(3), Some(4)]);
        assert_eq!(read.texts.len(), 4);
    }

    /// Three blocks against four is a different offer, never "unchanged".
    #[test]
    fn a_different_card_count_is_a_full_change() {
        let three = vec![RgbaImage::new(40, 10); 3];
        let four = vec![RgbaImage::new(40, 10); 4];
        assert_eq!(Fingerprint::of(&three).distance(&Fingerprint::of(&four)), 255.0);
    }
}
