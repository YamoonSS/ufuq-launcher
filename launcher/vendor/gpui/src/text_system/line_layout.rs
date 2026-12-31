use crate::{FontId, GlyphId, Pixels, PlatformTextSystem, Point, SharedString, Size, point, px};
use collections::FxHashMap;
use parking_lot::{Mutex, RwLock, RwLockUpgradableReadGuard};
use smallvec::SmallVec;
use std::{
    borrow::Borrow,
    hash::{Hash, Hasher},
    ops::Range,
    sync::Arc,
};

use super::LineWrapper;

/// A laid out and styled line of text
#[derive(Default, Debug)]
pub struct LineLayout {
    /// The font size for this line
    pub font_size: Pixels,
    /// The width of the line
    pub width: Pixels,
    /// The ascent of the line
    pub ascent: Pixels,
    /// The descent of the line
    pub descent: Pixels,
    /// The shaped runs that make up this line
    pub runs: Vec<ShapedRun>,
    /// The length of the line in utf-8 bytes
    pub len: usize,
}

/// A run of text that has been shaped .
#[derive(Debug, Clone)]
pub struct ShapedRun {
    /// The font id for this run
    pub font_id: FontId,
    /// The glyphs that make up this run
    pub glyphs: Vec<ShapedGlyph>,
}

/// A single glyph, ready to paint.
#[derive(Clone, Debug)]
pub struct ShapedGlyph {
    /// The ID for this glyph, as determined by the text system.
    pub id: GlyphId,

    /// The position of this glyph in its containing line.
    pub position: Point<Pixels>,

    /// The index of this glyph in the original text.
    pub index: usize,

    /// Whether this glyph is an emoji
    pub is_emoji: bool,
}

/// Where the glyphs of a layout fall once it is wrapped, for a layout whose glyphs do not sit left
/// to right in reading order. Glyphs are numbered in reading order across all runs.
/// (Horizon: ported from the bidi work in sonorahq/gpui PR #25.)
pub(crate) struct BidiLines {
    /// Each glyph's run and its place in that run.
    pub(crate) glyphs: Vec<(usize, usize)>,
    /// Each glyph's left edge, from the left edge of the wrapped line it falls on.
    pub(crate) x: Vec<Pixels>,
    /// How much of the line each glyph covers.
    pub(crate) advance: Vec<Pixels>,
    /// The glyphs on each wrapped line, and how wide that line is.
    pub(crate) lines: Vec<(Range<usize>, Pixels)>,
}

/// The glyphs drawn for one or more characters, as one piece of a line.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Cluster {
    /// The byte index of the first character the cluster draws.
    index: usize,
    left: Pixels,
    right: Pixels,
    /// Whether the cluster is read right to left, which puts the caret before it on its right
    /// edge.
    rtl: bool,
}

impl LineLayout {
    /// The index for the character at the given x coordinate
    pub fn index_for_x(&self, x: Pixels) -> Option<usize> {
        if x >= self.width {
            None
        } else if !self.reads_left_to_right() {
            Some(cluster_at(&self.reading_clusters(), x))
        } else {
            for run in self.runs.iter().rev() {
                for glyph in run.glyphs.iter().rev() {
                    if glyph.position.x <= x {
                        return Some(glyph.index);
                    }
                }
            }
            Some(0)
        }
    }

    /// closest_index_for_x returns the character boundary closest to the given x coordinate
    /// (e.g. to handle aligning up/down arrow keys)
    pub fn closest_index_for_x(&self, x: Pixels) -> usize {
        if !self.reads_left_to_right() {
            return closest_caret(&self.reading_clusters(), x, self.len);
        }
        let mut prev_index = 0;
        let mut prev_x = px(0.);

        for run in self.runs.iter() {
            for glyph in run.glyphs.iter() {
                if glyph.position.x >= x {
                    if glyph.position.x - x < x - prev_x {
                        return glyph.index;
                    } else {
                        return prev_index;
                    }
                }
                prev_index = glyph.index;
                prev_x = glyph.position.x;
            }
        }

        if self.len == 1 {
            if x > self.width / 2. {
                return 1;
            } else {
                return 0;
            }
        }

        self.len
    }

    /// The x position of the character at the given index
    pub fn x_for_index(&self, index: usize) -> Pixels {
        if !self.reads_left_to_right() {
            return caret_x(&self.reading_clusters(), index, self.width);
        }
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return glyph.position.x;
                }
            }
        }
        self.width
    }

    /// Whether each glyph sits at or right of the one before it and draws a character at or after
    /// it, as in left-to-right text. Right-to-left text breaks one of the two, depending on whether
    /// the shaper hands its glyphs over in reading order or in visual order, and the layout is then
    /// measured by where its glyphs sit rather than by the order they come in.
    /// (Horizon: ported from sonorahq/gpui PR #25.)
    pub fn reads_left_to_right(&self) -> bool {
        let mut last = (0, Pixels::MIN);
        self.runs.iter().flat_map(|run| &run.glyphs).all(|glyph| {
            let ordered = glyph.index >= last.0 && glyph.position.x >= last.1;
            last = (glyph.index, glyph.position.x);
            ordered
        })
    }

    /// Each glyph's run and its place in that run, in reading order. Shapers hand right-to-left
    /// glyphs over in visual order or in a mix of both, so the character each glyph draws decides
    /// the order, and glyphs drawing the same character keep the order they were shaped in.
    fn reading_order(&self) -> Vec<(usize, usize)> {
        let mut glyphs = self
            .runs
            .iter()
            .enumerate()
            .flat_map(|(run_ix, run)| (0..run.glyphs.len()).map(move |glyph_ix| (run_ix, glyph_ix)))
            .collect::<Vec<_>>();
        glyphs.sort_by_key(|&(run_ix, glyph_ix)| self.runs[run_ix].glyphs[glyph_ix].index);
        glyphs
    }

    /// Where each glyph falls once this layout is wrapped at `boundaries`, for a layout that does
    /// not read left to right. Each glyph covers the line up to the next glyph to its right, and a
    /// wrapped line lays the glyphs between two boundaries side by side in the order they sat
    /// unwrapped, so right-to-left text still reads from the right on every line.
    pub(crate) fn bidi_lines(&self, boundaries: &[WrapBoundary]) -> BidiLines {
        let glyphs = self.reading_order();
        let x_of = |flat: usize| {
            let (run_ix, glyph_ix) = glyphs[flat];
            self.runs[run_ix].glyphs[glyph_ix].position.x
        };

        let mut order = (0..glyphs.len()).collect::<Vec<_>>();
        order.sort_by_key(|&flat| x_of(flat));
        let mut advance = vec![Pixels::ZERO; glyphs.len()];
        for (at, &flat) in order.iter().enumerate() {
            let right = order.get(at + 1).map_or(self.width, |&next| x_of(next));
            advance[flat] = (right - x_of(flat)).max(Pixels::ZERO);
        }

        let mut starts = vec![0];
        starts.extend(boundaries.iter().filter_map(|boundary| {
            glyphs
                .iter()
                .position(|&glyph| glyph == (boundary.run_ix, boundary.glyph_ix))
        }));
        starts.sort_unstable();
        starts.dedup();
        let mut x = vec![Pixels::ZERO; glyphs.len()];
        let mut widths = vec![Pixels::ZERO; starts.len()];
        for &flat in &order {
            let line = starts.partition_point(|&start| start <= flat) - 1;
            x[flat] = widths[line];
            widths[line] += advance[flat];
        }
        let ends = starts.iter().skip(1).copied().chain([glyphs.len()]);
        let lines = starts
            .iter()
            .copied()
            .zip(ends)
            .zip(widths)
            .map(|((start, end), width)| (start..end, width))
            .collect();

        BidiLines {
            glyphs,
            x,
            advance,
            lines,
        }
    }

    /// The clusters of this layout as it sits unwrapped, in reading order.
    fn reading_clusters(&self) -> Vec<Cluster> {
        let lines = self.bidi_lines(&[]);
        clusters(self, &lines, 0..lines.glyphs.len())
    }

    /// The corresponding Font at the given index
    pub fn font_id_for_index(&self, index: usize) -> Option<FontId> {
        for run in &self.runs {
            for glyph in &run.glyphs {
                if glyph.index >= index {
                    return Some(run.font_id);
                }
            }
        }
        None
    }

    fn compute_wrap_boundaries(
        &self,
        text: &str,
        wrap_width: Pixels,
        max_lines: Option<usize>,
    ) -> SmallVec<[WrapBoundary; 1]> {
        let mut boundaries = SmallVec::new();
        let mut first_non_whitespace_ix = None;
        let mut last_candidate_ix = None;
        let mut last_candidate_x = px(0.);
        let mut last_boundary_at = 0;
        let mut last_boundary_x = px(0.);
        let mut prev_ch = '\0';
        let (order, end) = match self.reads_left_to_right() {
            true => (
                self.runs
                    .iter()
                    .enumerate()
                    .flat_map(|(run_ix, run)| {
                        run.glyphs.iter().enumerate().map(move |(glyph_ix, glyph)| {
                            (WrapBoundary { run_ix, glyph_ix }, glyph.position.x)
                        })
                    })
                    .collect::<Vec<_>>(),
                self.width,
            ),
            false => {
                let lines = self.bidi_lines(&[]);
                let mut at = Pixels::ZERO;
                let order = lines
                    .glyphs
                    .iter()
                    .zip(&lines.advance)
                    .map(|(&(run_ix, glyph_ix), &advance)| {
                        let x = at;
                        at += advance;
                        (WrapBoundary { run_ix, glyph_ix }, x)
                    })
                    .collect::<Vec<_>>();
                (order, at)
            }
        };
        let mut glyphs = order
            .into_iter()
            .enumerate()
            .map(|(at, (boundary, x))| {
                let index = self.runs[boundary.run_ix].glyphs[boundary.glyph_ix].index;
                let character = text[index..].chars().next().unwrap();
                (at, boundary, character, x)
            })
            .peekable();

        while let Some((at, boundary, ch, x)) = glyphs.next() {
            if ch == '\n' {
                continue;
            }

            // Here is very similar to `LineWrapper::wrap_line` to determine text wrapping,
            // but there are some differences, so we have to duplicate the code here.
            if LineWrapper::is_word_char(ch) {
                if prev_ch == ' ' && ch != ' ' && first_non_whitespace_ix.is_some() {
                    last_candidate_ix = Some((boundary, at));
                    last_candidate_x = x;
                }
            } else {
                if ch != ' ' && first_non_whitespace_ix.is_some() {
                    last_candidate_ix = Some((boundary, at));
                    last_candidate_x = x;
                }
            }

            if ch != ' ' && first_non_whitespace_ix.is_none() {
                first_non_whitespace_ix = Some(boundary);
            }

            let next_x = glyphs.peek().map_or(end, |(_, _, _, x)| *x);
            let width = next_x - last_boundary_x;

            if width > wrap_width && at > last_boundary_at {
                // When used line_clamp, we should limit the number of lines.
                if let Some(max_lines) = max_lines
                    && boundaries.len() >= max_lines - 1
                {
                    break;
                }

                let (wrap_at, wrap_at_x) = match last_candidate_ix.take() {
                    Some((candidate, candidate_at)) => {
                        last_boundary_at = candidate_at;
                        (candidate, last_candidate_x)
                    }
                    None => {
                        last_boundary_at = at;
                        (boundary, x)
                    }
                };
                last_boundary_x = wrap_at_x;
                boundaries.push(wrap_at);
            }
            prev_ch = ch;
        }

        boundaries
    }
}

/// A line of text that has been wrapped to fit a given width
#[derive(Default, Debug)]
pub struct WrappedLineLayout {
    /// The line layout, pre-wrapping.
    pub unwrapped_layout: Arc<LineLayout>,

    /// The boundaries at which the line was wrapped
    pub wrap_boundaries: SmallVec<[WrapBoundary; 1]>,

    /// The width of the line, if it was wrapped
    pub wrap_width: Option<Pixels>,
}

/// A boundary at which a line was wrapped
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct WrapBoundary {
    /// The index in the run just before the line was wrapped
    pub run_ix: usize,
    /// The index of the glyph just before the line was wrapped
    pub glyph_ix: usize,
}

impl WrappedLineLayout {
    /// The length of the underlying text, in utf8 bytes.
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.unwrapped_layout.len
    }

    /// The width of this line, in pixels, whether or not it was wrapped.
    pub fn width(&self) -> Pixels {
        self.wrap_width
            .unwrap_or(Pixels::MAX)
            .min(self.unwrapped_layout.width)
    }

    /// The size of the whole wrapped text, for the given line_height.
    /// can span multiple lines if there are multiple wrap boundaries.
    pub fn size(&self, line_height: Pixels) -> Size<Pixels> {
        Size {
            width: self.width(),
            height: line_height * (self.wrap_boundaries.len() + 1),
        }
    }

    /// The ascent of a line in this layout
    pub fn ascent(&self) -> Pixels {
        self.unwrapped_layout.ascent
    }

    /// The descent of a line in this layout
    pub fn descent(&self) -> Pixels {
        self.unwrapped_layout.descent
    }

    /// The wrap boundaries in this layout
    pub fn wrap_boundaries(&self) -> &[WrapBoundary] {
        &self.wrap_boundaries
    }

    /// The font size of this layout
    pub fn font_size(&self) -> Pixels {
        self.unwrapped_layout.font_size
    }

    /// The runs in this layout, sans wrapping
    pub fn runs(&self) -> &[ShapedRun] {
        &self.unwrapped_layout.runs
    }

    /// The index corresponding to a given position in this layout for the given line height.
    ///
    /// See also [`Self::closest_index_for_position`].
    pub fn index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, false)
    }

    /// The closest index to a given position in this layout for the given line height.
    ///
    /// Closest means the character boundary closest to the given position.
    ///
    /// See also [`LineLayout::closest_index_for_x`].
    pub fn closest_index_for_position(
        &self,
        position: Point<Pixels>,
        line_height: Pixels,
    ) -> Result<usize, usize> {
        self._index_for_position(position, line_height, true)
    }

    fn _index_for_position(
        &self,
        mut position: Point<Pixels>,
        line_height: Pixels,
        closest: bool,
    ) -> Result<usize, usize> {
        let wrapped_line_ix = (position.y / line_height) as usize;

        let wrapped_line_start_index;
        let wrapped_line_start_x;
        if wrapped_line_ix > 0 {
            let Some(line_start_boundary) = self.wrap_boundaries.get(wrapped_line_ix - 1) else {
                return Err(0);
            };
            let run = &self.unwrapped_layout.runs[line_start_boundary.run_ix];
            let glyph = &run.glyphs[line_start_boundary.glyph_ix];
            wrapped_line_start_index = glyph.index;
            wrapped_line_start_x = glyph.position.x;
        } else {
            wrapped_line_start_index = 0;
            wrapped_line_start_x = Pixels::ZERO;
        };

        let wrapped_line_end_index;
        let wrapped_line_end_x;
        if wrapped_line_ix < self.wrap_boundaries.len() {
            let next_wrap_boundary_ix = wrapped_line_ix;
            let next_wrap_boundary = self.wrap_boundaries[next_wrap_boundary_ix];
            let run = &self.unwrapped_layout.runs[next_wrap_boundary.run_ix];
            let glyph = &run.glyphs[next_wrap_boundary.glyph_ix];
            wrapped_line_end_index = glyph.index;
            wrapped_line_end_x = glyph.position.x;
        } else {
            wrapped_line_end_index = self.unwrapped_layout.len;
            wrapped_line_end_x = self.unwrapped_layout.width;
        };

        let mut position_in_unwrapped_line = position;
        position_in_unwrapped_line.x += wrapped_line_start_x;
        if position_in_unwrapped_line.x < wrapped_line_start_x {
            Err(wrapped_line_start_index)
        } else if position_in_unwrapped_line.x >= wrapped_line_end_x {
            Err(wrapped_line_end_index)
        } else {
            if closest {
                Ok(self
                    .unwrapped_layout
                    .closest_index_for_x(position_in_unwrapped_line.x))
            } else {
                Ok(self
                    .unwrapped_layout
                    .index_for_x(position_in_unwrapped_line.x)
                    .unwrap())
            }
        }
    }

    /// Returns the pixel position for the given byte index.
    pub fn position_for_index(&self, index: usize, line_height: Pixels) -> Option<Point<Pixels>> {
        let mut line_start_ix = 0;
        let mut line_end_indices = self
            .wrap_boundaries
            .iter()
            .map(|wrap_boundary| {
                let run = &self.unwrapped_layout.runs[wrap_boundary.run_ix];
                let glyph = &run.glyphs[wrap_boundary.glyph_ix];
                glyph.index
            })
            .chain([self.len()])
            .enumerate();
        for (ix, line_end_ix) in line_end_indices {
            let line_y = ix as f32 * line_height;
            if index < line_start_ix {
                break;
            } else if index > line_end_ix {
                line_start_ix = line_end_ix;
                continue;
            } else {
                let line_start_x = self.unwrapped_layout.x_for_index(line_start_ix);
                let x = self.unwrapped_layout.x_for_index(index) - line_start_x;
                return Some(point(x, line_y));
            }
        }

        None
    }
}

pub(crate) struct LineLayoutCache {
    previous_frame: Mutex<FrameCache>,
    current_frame: RwLock<FrameCache>,
    platform_text_system: Arc<dyn PlatformTextSystem>,
}

#[derive(Default)]
struct FrameCache {
    lines: FxHashMap<Arc<CacheKey>, Arc<LineLayout>>,
    wrapped_lines: FxHashMap<Arc<CacheKey>, Arc<WrappedLineLayout>>,
    used_lines: Vec<Arc<CacheKey>>,
    used_wrapped_lines: Vec<Arc<CacheKey>>,
}

#[derive(Clone, Default)]
pub(crate) struct LineLayoutIndex {
    lines_index: usize,
    wrapped_lines_index: usize,
}

impl LineLayoutCache {
    pub fn new(platform_text_system: Arc<dyn PlatformTextSystem>) -> Self {
        Self {
            previous_frame: Mutex::default(),
            current_frame: RwLock::default(),
            platform_text_system,
        }
    }

    pub fn layout_index(&self) -> LineLayoutIndex {
        let frame = self.current_frame.read();
        LineLayoutIndex {
            lines_index: frame.used_lines.len(),
            wrapped_lines_index: frame.used_wrapped_lines.len(),
        }
    }

    pub fn reuse_layouts(&self, range: Range<LineLayoutIndex>) {
        let mut previous_frame = &mut *self.previous_frame.lock();
        let mut current_frame = &mut *self.current_frame.write();

        for key in &previous_frame.used_lines[range.start.lines_index..range.end.lines_index] {
            if let Some((key, line)) = previous_frame.lines.remove_entry(key) {
                current_frame.lines.insert(key, line);
            }
            current_frame.used_lines.push(key.clone());
        }

        for key in &previous_frame.used_wrapped_lines
            [range.start.wrapped_lines_index..range.end.wrapped_lines_index]
        {
            if let Some((key, line)) = previous_frame.wrapped_lines.remove_entry(key) {
                current_frame.wrapped_lines.insert(key, line);
            }
            current_frame.used_wrapped_lines.push(key.clone());
        }
    }

    pub fn truncate_layouts(&self, index: LineLayoutIndex) {
        let mut current_frame = &mut *self.current_frame.write();
        current_frame.used_lines.truncate(index.lines_index);
        current_frame
            .used_wrapped_lines
            .truncate(index.wrapped_lines_index);
    }

    pub fn finish_frame(&self) {
        let mut prev_frame = self.previous_frame.lock();
        let mut curr_frame = self.current_frame.write();
        std::mem::swap(&mut *prev_frame, &mut *curr_frame);
        curr_frame.lines.clear();
        curr_frame.wrapped_lines.clear();
        curr_frame.used_lines.clear();
        curr_frame.used_wrapped_lines.clear();
    }

    pub fn layout_wrapped_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        wrap_width: Option<Pixels>,
        max_lines: Option<usize>,
    ) -> Arc<WrappedLineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            wrap_width,
            force_width: None,
        } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.wrapped_lines.get(key) {
            return layout.clone();
        }

        let previous_frame_entry = self.previous_frame.lock().wrapped_lines.remove_entry(key);
        if let Some((key, layout)) = previous_frame_entry {
            let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
            current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);
            layout
        } else {
            drop(current_frame);
            let text = SharedString::from(text);
            let unwrapped_layout = self.layout_line::<&SharedString>(&text, font_size, runs, None);
            let wrap_boundaries = if let Some(wrap_width) = wrap_width {
                unwrapped_layout.compute_wrap_boundaries(text.as_ref(), wrap_width, max_lines)
            } else {
                SmallVec::new()
            };
            let layout = Arc::new(WrappedLineLayout {
                unwrapped_layout,
                wrap_boundaries,
                wrap_width,
            });
            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                wrap_width,
                force_width: None,
            });

            let mut current_frame = self.current_frame.write();
            current_frame
                .wrapped_lines
                .insert(key.clone(), layout.clone());
            current_frame.used_wrapped_lines.push(key);

            layout
        }
    }

    pub fn layout_line<Text>(
        &self,
        text: Text,
        font_size: Pixels,
        runs: &[FontRun],
        force_width: Option<Pixels>,
    ) -> Arc<LineLayout>
    where
        Text: AsRef<str>,
        SharedString: From<Text>,
    {
        let key = &CacheKeyRef {
            text: text.as_ref(),
            font_size,
            runs,
            wrap_width: None,
            force_width,
        } as &dyn AsCacheKeyRef;

        let current_frame = self.current_frame.upgradable_read();
        if let Some(layout) = current_frame.lines.get(key) {
            return layout.clone();
        }

        let mut current_frame = RwLockUpgradableReadGuard::upgrade(current_frame);
        if let Some((key, layout)) = self.previous_frame.lock().lines.remove_entry(key) {
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        } else {
            let text = SharedString::from(text);
            let mut layout = self
                .platform_text_system
                .layout_line(&text, font_size, runs);

            if let Some(force_width) = force_width {
                let mut glyph_pos = 0;
                for run in layout.runs.iter_mut() {
                    for glyph in run.glyphs.iter_mut() {
                        if (glyph.position.x - glyph_pos * force_width).abs() > px(1.) {
                            glyph.position.x = glyph_pos * force_width;
                        }
                        glyph_pos += 1;
                    }
                }
            }

            let key = Arc::new(CacheKey {
                text,
                font_size,
                runs: SmallVec::from(runs),
                wrap_width: None,
                force_width,
            });
            let layout = Arc::new(layout);
            current_frame.lines.insert(key.clone(), layout.clone());
            current_frame.used_lines.push(key);
            layout
        }
    }
}

/// A run of text with a single font.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct FontRun {
    pub(crate) len: usize,
    pub(crate) font_id: FontId,
}

trait AsCacheKeyRef {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_>;
}

#[derive(Clone, Debug, Eq)]
struct CacheKey {
    text: SharedString,
    font_size: Pixels,
    runs: SmallVec<[FontRun; 1]>,
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

#[derive(Copy, Clone, PartialEq, Eq, Hash)]
struct CacheKeyRef<'a> {
    text: &'a str,
    font_size: Pixels,
    runs: &'a [FontRun],
    wrap_width: Option<Pixels>,
    force_width: Option<Pixels>,
}

impl PartialEq for dyn AsCacheKeyRef + '_ {
    fn eq(&self, other: &dyn AsCacheKeyRef) -> bool {
        self.as_cache_key_ref() == other.as_cache_key_ref()
    }
}

impl Eq for dyn AsCacheKeyRef + '_ {}

impl Hash for dyn AsCacheKeyRef + '_ {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state)
    }
}

impl AsCacheKeyRef for CacheKey {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        CacheKeyRef {
            text: &self.text,
            font_size: self.font_size,
            runs: self.runs.as_slice(),
            wrap_width: self.wrap_width,
            force_width: self.force_width,
        }
    }
}

impl PartialEq for CacheKey {
    fn eq(&self, other: &Self) -> bool {
        self.as_cache_key_ref().eq(&other.as_cache_key_ref())
    }
}

impl Hash for CacheKey {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.as_cache_key_ref().hash(state);
    }
}

impl<'a> Borrow<dyn AsCacheKeyRef + 'a> for Arc<CacheKey> {
    fn borrow(&self) -> &(dyn AsCacheKeyRef + 'a) {
        self.as_ref() as &dyn AsCacheKeyRef
    }
}

impl AsCacheKeyRef for CacheKeyRef<'_> {
    fn as_cache_key_ref(&self) -> CacheKeyRef<'_> {
        *self
    }
}


/// The clusters among `range` of `lines`, in reading order, each with the side it is read from.
/// (Horizon: ported from sonorahq/gpui PR #25.)
fn clusters(layout: &LineLayout, lines: &BidiLines, range: Range<usize>) -> Vec<Cluster> {
    let mut clusters: Vec<Cluster> = Vec::new();
    for flat in range {
        let (run_ix, glyph_ix) = lines.glyphs[flat];
        let index = layout.runs[run_ix].glyphs[glyph_ix].index;
        let left = lines.x[flat];
        let right = left + lines.advance[flat];
        match clusters.last_mut() {
            Some(last) if last.index == index => {
                last.left = last.left.min(left);
                last.right = last.right.max(right);
            }
            _ => clusters.push(Cluster {
                index,
                left,
                right,
                rtl: false,
            }),
        }
    }

    let lefts = clusters
        .iter()
        .map(|cluster| cluster.left)
        .collect::<Vec<_>>();
    for (at, cluster) in clusters.iter_mut().enumerate() {
        let next = lefts.get(at + 1).is_some_and(|&next| next < cluster.left);
        let previous = at
            .checked_sub(1)
            .is_some_and(|before| lefts[before] > cluster.left);
        cluster.rtl = next || previous;
    }
    clusters
}

/// Where the caret before byte `index` sits among `clusters`: on the edge of the cluster it comes
/// before that is read first, or past the last cluster on its far side.
fn caret_x(clusters: &[Cluster], index: usize, end: Pixels) -> Pixels {
    let edge = |cluster: &Cluster, before: bool| match cluster.rtl == before {
        true => cluster.right,
        false => cluster.left,
    };
    match clusters.iter().find(|cluster| cluster.index >= index) {
        Some(cluster) => edge(cluster, true),
        None => clusters.last().map_or(end, |last| edge(last, false)),
    }
}

/// The byte index of the caret position nearest `x`. Each cluster offers the caret before it and
/// the one after it, on its two edges.
fn closest_caret(clusters: &[Cluster], x: Pixels, len: usize) -> usize {
    let mut closest = (len, Pixels::MAX);
    for (at, cluster) in clusters.iter().enumerate() {
        let after = clusters.get(at + 1).map_or(len, |next| next.index);
        let (before_x, after_x) = match cluster.rtl {
            true => (cluster.right, cluster.left),
            false => (cluster.left, cluster.right),
        };
        for (index, edge) in [(cluster.index, before_x), (after, after_x)] {
            let distance = (edge - x).abs();
            if distance < closest.1 {
                closest = (index, distance);
            }
        }
    }
    closest.0
}

/// The byte index of the cluster under `x`, or of the nearest one when `x` falls between them.
fn cluster_at(clusters: &[Cluster], x: Pixels) -> usize {
    clusters
        .iter()
        .find(|cluster| cluster.left <= x && x < cluster.right)
        .or_else(|| {
            clusters
                .iter()
                .min_by_key(|cluster| (cluster.left - x).abs().min((cluster.right - x).abs()))
        })
        .map_or(0, |cluster| cluster.index)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph_at(x: f32, index: usize) -> ShapedGlyph {
        ShapedGlyph {
            id: GlyphId(0),
            position: point(px(x), px(0.)),
            index,
            is_emoji: false,
        }
    }

    fn make_layout(glyphs: Vec<ShapedGlyph>) -> LineLayout {
        LineLayout {
            runs: vec![ShapedRun {
                font_id: FontId(0),
                glyphs,
            }],
            ..Default::default()
        }
    }

    /// Four two-byte letters read right to left, each 10px wide, placed the way DirectWrite
    /// places them: the first letter read sits at the right.
    fn right_to_left() -> LineLayout {
        LineLayout {
            width: px(40.),
            len: 8,
            ..make_layout(vec![
                glyph_at(30., 0),
                glyph_at(20., 2),
                glyph_at(10., 4),
                glyph_at(0., 6),
            ])
        }
    }

    #[test]
    fn left_to_right_text_keeps_its_own_measures() {
        let layout = make_layout(vec![glyph_at(0., 0), glyph_at(8., 1), glyph_at(16., 2)]);
        assert!(layout.reads_left_to_right());
        assert_eq!(layout.x_for_index(1), px(8.));
    }

    #[test]
    fn right_to_left_carets_sit_on_the_right_of_what_follows_them() {
        let layout = right_to_left();
        assert!(!layout.reads_left_to_right());

        assert_eq!(layout.x_for_index(0), px(40.));
        assert_eq!(layout.x_for_index(2), px(30.));
        assert_eq!(layout.x_for_index(8), px(0.));

        assert_eq!(layout.closest_index_for_x(px(39.)), 0);
        assert_eq!(layout.closest_index_for_x(px(21.)), 4);
        assert_eq!(layout.closest_index_for_x(px(1.)), 8);

        assert_eq!(layout.index_for_x(px(35.)), Some(0));
        assert_eq!(layout.index_for_x(px(5.)), Some(6));
    }

    #[test]
    fn a_caret_among_right_to_left_letters_inside_left_to_right_text() {
        let layout = LineLayout {
            width: px(50.),
            len: 7,
            ..make_layout(vec![
                glyph_at(10., 0),
                glyph_at(0., 2),
                glyph_at(20., 4),
                glyph_at(30., 5),
                glyph_at(40., 6),
            ])
        };

        assert_eq!(layout.x_for_index(0), px(20.));
        assert_eq!(layout.x_for_index(2), px(10.));
        assert_eq!(layout.x_for_index(5), px(30.));
        assert_eq!(layout.x_for_index(7), px(50.));
    }

    #[test]
    fn wrapped_right_to_left_lines_keep_reading_from_the_right() {
        let layout = right_to_left();
        let lines = layout.bidi_lines(&[WrapBoundary {
            run_ix: 0,
            glyph_ix: 2,
        }]);

        assert_eq!(lines.lines, vec![(0..2, px(20.)), (2..4, px(20.))]);
        assert_eq!(lines.x, vec![px(10.), px(0.), px(10.), px(0.)]);
    }

    #[test]
    fn right_to_left_text_wraps_between_its_words() {
        let layout = LineLayout {
            width: px(50.),
            len: 9,
            ..make_layout(vec![
                glyph_at(40., 0),
                glyph_at(30., 2),
                glyph_at(20., 4),
                glyph_at(10., 5),
                glyph_at(0., 7),
            ])
        };

        let boundaries = layout.compute_wrap_boundaries("אב גד", px(35.), None);
        assert_eq!(
            boundaries.as_slice(),
            &[WrapBoundary {
                run_ix: 0,
                glyph_ix: 3
            }]
        );
    }
}
