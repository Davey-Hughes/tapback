//! Terminal image backend seam, cell sizing, and per-conversation decoded image store.

use std::cmp::Reverse;
use std::collections::hash_map::RandomState;
use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::{self, Write as _};
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use image::metadata::Orientation;
use image::{DynamicImage, ImageDecoder, ImageFormat, ImageReader};
use ratatui::buffer::Buffer;
use ratatui::layout::{Rect, Size};
use ratatui::widgets::Widget;
use ratatui_image::picker::cap_parser::Parser;
use ratatui_image::picker::{Capability, Picker, ProtocolType};
use ratatui_image::protocol::kitty::Kitty;
use ratatui_image::sliced::{SignedPosition, SlicedImage, SlicedProtocol};
use ratatui_image::{FontSize, Resize};
use tapback_core::session::{AttachmentKind, Body, ConversationView, MessageKey, PreviewState};

/// Maximum width of an inline photo in terminal columns.
pub const MAX_IMAGE_COLS: u16 = 36;
/// Maximum height of an inline photo in terminal rows.
pub const MAX_IMAGE_ROWS: u16 = 14;
/// Maximum decoded inline photos kept ready per chat before LRU eviction releases Kitty VRAM.
pub const MAX_READY_IMAGES: usize = 48;

/// Identifies one attachment slot on a stored message: `(message_id, attachment_index)`.
pub type PhotoKey = (i64, usize);

/// Computes the terminal cell dimensions for an image using `Resize::Fit(None)` aspect-preserving
/// math, clamped to `1..=max`. Returns `Size::new(0, 0)` only when any input dimension is `0`.
#[must_use]
pub fn cell_size(px: (u32, u32), font: (u16, u16), max: (u16, u16)) -> Size {
    let (px_w, px_h) = px;
    let (font_w, font_h) = font;
    let (max_w, max_h) = max;
    if px_w == 0 || px_h == 0 || font_w == 0 || font_h == 0 || max_w == 0 || max_h == 0 {
        return Size::new(0, 0);
    }
    let avail_w = u32::from(max_w) * u32::from(font_w);
    let avail_h = u32::from(max_h) * u32::from(font_h);
    let nwidth = avail_w.min(px_w);
    let nheight = avail_h.min(px_h);
    let ratio = (f64::from(nwidth) / f64::from(px_w)).min(f64::from(nheight) / f64::from(px_h));
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded positive value bounded by u32::MAX"
    )]
    let nw = ((f64::from(px_w) * ratio).round() as u64).max(1);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "rounded positive value bounded by u32::MAX"
    )]
    let nh = ((f64::from(px_h) * ratio).round() as u64).max(1);
    let cols = u16::try_from(nw.div_ceil(u64::from(font_w))).unwrap_or(max_w);
    let rows = u16::try_from(nh.div_ceil(u64::from(font_h))).unwrap_or(max_h);
    Size::new(cols.clamp(1, max_w), rows.clamp(1, max_h))
}

/// A decoded and terminal-encoded photo ready to draw into a ratatui buffer.
pub trait PreparedImage: Send {
    fn size(&self) -> Size;
    fn render(&mut self, area: Rect, pos: (i16, i16), buf: &mut Buffer);
    /// Returns the Kitty image ID only after this image has actually been transmitted to a buffer.
    fn kitty_id(&self) -> Option<u32> {
        None
    }
}

/// Seam between `ImageStore` / decode worker and the terminal image protocol implementation.
pub trait ImageBackend: Send + Sync {
    fn font_size(&self) -> (u16, u16);

    /// Reads the pixel dimensions `(width, height)` of the preview at `path`.
    ///
    /// # Errors
    /// Returns an error if the file cannot be opened or its image header is invalid.
    fn dimensions(&self, path: &Path) -> io::Result<(u32, u32)>;

    /// Decodes and encodes the preview at `path` to fit within `target` cells.
    ///
    /// # Errors
    /// Returns an error if the image cannot be opened, decoded, or encoded.
    fn prepare(&self, path: &Path, target: Size) -> io::Result<Box<dyn PreparedImage>>;

    fn delete_escape(&self, _ids: &[u32]) -> Option<String> {
        None
    }
}

/// Reads the upright pixel dimensions of a JPEG file from its header and EXIF orientation without
/// decoding the full image.
///
/// # Errors
/// Returns an error if `path` cannot be opened or does not contain a valid JPEG header.
pub fn read_jpeg_dimensions(path: &Path) -> io::Result<(u32, u32)> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut decoder = ImageReader::with_format(reader, ImageFormat::Jpeg)
        .into_decoder()
        .map_err(image_error_to_io)?;
    let dims = decoder.dimensions();
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    Ok(oriented_dimensions(dims, orientation))
}

fn oriented_dimensions((width, height): (u32, u32), orientation: Orientation) -> (u32, u32) {
    match orientation {
        Orientation::Rotate90
        | Orientation::Rotate270
        | Orientation::Rotate90FlipH
        | Orientation::Rotate270FlipH => (height, width),
        Orientation::NoTransforms
        | Orientation::Rotate180
        | Orientation::FlipHorizontal
        | Orientation::FlipVertical => (width, height),
    }
}

/// Builds a Kitty graphics delete-by-id escape sequence for `ids`, wrapped for tmux when
/// `is_tmux` is true. Never emits delete-all commands so other panes' images remain untouched.
#[must_use]
pub fn kitty_delete_sequence(ids: &[u32], is_tmux: bool) -> Option<String> {
    let mut out = String::new();
    let (start, escape, end) = Parser::tmux_start_escape_end(is_tmux);
    for &id in ids {
        if id == 0 {
            continue;
        }
        let _ = write!(out, "{start}{escape}_Ga=d,d=I,i={id},q=2{escape}\\{end}");
    }
    (!out.is_empty()).then_some(out)
}

/// Computes the visible screen rectangle for an image of `size` placed at `pos` relative to
/// `area`, clipped to both `area` and `bounds`. Returns `None` when nothing intersects.
pub(crate) fn visible_image_rect(
    area: Rect,
    pos: (i16, i16),
    size: Size,
    bounds: Rect,
) -> Option<Rect> {
    if area.width == 0 || area.height == 0 || size.width == 0 || size.height == 0 {
        return None;
    }
    let px = i32::from(pos.0);
    let py = i32::from(pos.1);
    let width = i32::from(size.width);
    let height = i32::from(size.height);
    if py >= i32::from(area.height) || py + height <= 0 {
        return None;
    }
    if px >= i32::from(area.width) || px + width <= 0 {
        return None;
    }
    // `SlicedImage` clamps negative `x` to 0 without horizontal cropping; mirror that bound so
    // we never hand it an out-of-range `x` or mark an invisible image as transmitted.
    let rel_left = px.max(0);
    let rel_top = py.max(0);
    let rel_right = (rel_left + width).min(i32::from(area.width));
    let rel_bottom = (py + height).min(i32::from(area.height));
    let screen_left = i32::from(area.x) + rel_left;
    let screen_top = i32::from(area.y) + rel_top;
    let screen_right = i32::from(area.x) + rel_right;
    let screen_bottom = i32::from(area.y) + rel_bottom;
    let left = screen_left.max(i32::from(bounds.left()));
    let top = screen_top.max(i32::from(bounds.top()));
    let right = screen_right.min(i32::from(bounds.right()));
    let bottom = screen_bottom.min(i32::from(bounds.bottom()));
    if left >= right || top >= bottom {
        return None;
    }
    Some(Rect::new(
        u16::try_from(left).ok()?,
        u16::try_from(top).ok()?,
        u16::try_from(right - left).ok()?,
        u16::try_from(bottom - top).ok()?,
    ))
}

/// Real terminal image backend powered by `ratatui-image`.
#[derive(Debug)]
pub struct RatatuiBackend {
    picker: Picker,
    next_id: AtomicU32,
}

impl RatatuiBackend {
    #[must_use]
    pub fn new(picker: Picker) -> Self {
        Self {
            picker,
            next_id: AtomicU32::new(random_nonzero_u32()),
        }
    }
}

impl ImageBackend for RatatuiBackend {
    fn font_size(&self) -> (u16, u16) {
        let font = self.picker.font_size();
        (font.width, font.height)
    }

    fn dimensions(&self, path: &Path) -> io::Result<(u32, u32)> {
        read_jpeg_dimensions(path)
    }

    fn prepare(&self, path: &Path, target: Size) -> io::Result<Box<dyn PreparedImage>> {
        if target.width == 0 || target.height == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "target size must be non-zero",
            ));
        }
        let dyn_img = decode_jpeg(path)?;
        if dyn_img.width() == 0 || dyn_img.height() == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "image has zero dimensions",
            ));
        }
        let prepared = match self.picker.protocol_type() {
            ProtocolType::Kitty => {
                let id = next_kitty_id(&self.next_id);
                let caps = self.picker.capabilities();
                prepare_kitty(
                    &dyn_img,
                    target,
                    self.picker.font_size(),
                    id,
                    self.picker.tmux_detected(),
                    caps.contains(&Capability::KittyCompression),
                    caps.contains(&Capability::KittySharedMemory),
                )?
            }
            ProtocolType::Sixel | ProtocolType::Iterm2 | ProtocolType::Halfblocks => {
                let protocol = SlicedProtocol::new_with_resize(
                    &self.picker,
                    dyn_img,
                    target,
                    Resize::Fit(None),
                )
                .map_err(ratatui_error_to_io)?;
                RatatuiPreparedImage {
                    protocol,
                    kitty_id: None,
                    transmitted: false,
                }
            }
        };
        Ok(Box::new(prepared))
    }

    fn delete_escape(&self, ids: &[u32]) -> Option<String> {
        match self.picker.protocol_type() {
            ProtocolType::Kitty => kitty_delete_sequence(ids, self.picker.tmux_detected()),
            ProtocolType::Sixel | ProtocolType::Iterm2 | ProtocolType::Halfblocks => None,
        }
    }
}

struct RatatuiPreparedImage {
    protocol: SlicedProtocol,
    kitty_id: Option<u32>,
    transmitted: bool,
}

impl PreparedImage for RatatuiPreparedImage {
    fn size(&self) -> Size {
        self.protocol.size()
    }

    fn render(&mut self, area: Rect, pos: (i16, i16), buf: &mut Buffer) {
        if visible_image_rect(area, pos, self.protocol.size(), *buf.area()).is_none() {
            return;
        }
        Widget::render(
            SlicedImage::new(&self.protocol, SignedPosition::from(pos)),
            area,
            buf,
        );
        self.transmitted = true;
    }

    fn kitty_id(&self) -> Option<u32> {
        self.transmitted.then_some(self.kitty_id).flatten()
    }
}

fn prepare_kitty(
    dyn_img: &DynamicImage,
    target: Size,
    font_size: FontSize,
    id: u32,
    is_tmux: bool,
    compress: bool,
    smo: bool,
) -> io::Result<RatatuiPreparedImage> {
    let resize = Resize::Fit(None);
    let actual_size = resize.size_for(dyn_img, font_size, target);
    let resized = resize.resize(dyn_img, font_size, actual_size, None);
    let kitty = Kitty::new(resized, actual_size, id, is_tmux, compress, smo)
        .map_err(ratatui_error_to_io)?;
    Ok(RatatuiPreparedImage {
        protocol: SlicedProtocol::Kitty(kitty),
        kitty_id: Some(id),
        transmitted: false,
    })
}

fn decode_jpeg(path: &Path) -> io::Result<DynamicImage> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    let mut decoder = ImageReader::with_format(reader, ImageFormat::Jpeg)
        .into_decoder()
        .map_err(image_error_to_io)?;
    let orientation = decoder.orientation().unwrap_or(Orientation::NoTransforms);
    let mut image = DynamicImage::from_decoder(decoder).map_err(image_error_to_io)?;
    image.apply_orientation(orientation);
    Ok(image)
}

fn image_error_to_io(err: image::ImageError) -> io::Error {
    match err {
        image::ImageError::IoError(io_err) => io_err,
        other => io::Error::new(io::ErrorKind::InvalidData, other),
    }
}

fn ratatui_error_to_io(err: ratatui_image::errors::Errors) -> io::Error {
    match err {
        ratatui_image::errors::Errors::Io(io_err) => io_err,
        ratatui_image::errors::Errors::Image(img_err) => image_error_to_io(img_err),
        other => io::Error::other(other),
    }
}

fn random_nonzero_u32() -> u32 {
    let mut hasher = RandomState::new().build_hasher();
    hasher.write_u32(std::process::id());
    let hash = hasher.finish();
    let folded = ((hash >> 32) ^ hash) & u64::from(u32::MAX);
    let seed = u32::try_from(folded).unwrap_or(1);
    if seed == 0 { 1 } else { seed }
}

pub(crate) fn next_kitty_id(counter: &AtomicU32) -> u32 {
    loop {
        let id = counter.fetch_add(1, Ordering::Relaxed);
        if id != 0 {
            return id;
        }
    }
}

/// Work queued for the background decode thread.
#[derive(Clone, PartialEq, Eq)]
pub struct DecodeJob {
    pub generation: u64,
    pub key: PhotoKey,
    pub path: PathBuf,
    pub target: Size,
}

impl fmt::Debug for DecodeJob {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodeJob")
            .field("generation", &self.generation)
            .field("key", &self.key)
            .field("target", &self.target)
            .finish_non_exhaustive()
    }
}

/// Result returned by the background decode thread.
pub struct DecodeResult {
    pub generation: u64,
    pub key: PhotoKey,
    pub result: io::Result<Box<dyn PreparedImage>>,
}

impl fmt::Debug for DecodeResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DecodeResult")
            .field("generation", &self.generation)
            .field("key", &self.key)
            .field(
                "result",
                &self
                    .result
                    .as_ref()
                    .map(|img| img.size())
                    .map_err(io::Error::to_string),
            )
            .finish()
    }
}

/// Shared visibility-prioritized worklist between the UI loop and the background decode worker.
///
/// Replacing the pending list after each frame ensures fast scrolling never leaves stale
/// off-screen decodes queued ahead of currently visible photos.
pub struct DecodeQueue {
    state: Mutex<DecodeQueueState>,
    wake: Condvar,
}

struct DecodeQueueState {
    pending: VecDeque<DecodeJob>,
    in_flight: Option<(u64, PhotoKey)>,
    closed: bool,
}

/// Handle held by the UI loop to publish visible decode jobs and close the queue on drop.
pub struct DecodeWorklist {
    queue: Arc<DecodeQueue>,
}

impl DecodeQueue {
    #[must_use]
    pub fn pair() -> (DecodeWorklist, Arc<Self>) {
        let queue = Arc::new(Self {
            state: Mutex::new(DecodeQueueState {
                pending: VecDeque::new(),
                in_flight: None,
                closed: false,
            }),
            wake: Condvar::new(),
        });
        let worklist = DecodeWorklist {
            queue: Arc::clone(&queue),
        };
        (worklist, queue)
    }

    pub fn replace(&self, jobs: Vec<DecodeJob>) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.pending.clear();
        for job in jobs {
            if state.in_flight != Some((job.generation, job.key)) {
                state.pending.push_back(job);
            }
        }
        if !state.pending.is_empty() {
            self.wake.notify_one();
        }
    }

    pub fn pop(&self, current_generation: &AtomicU64) -> Option<DecodeJob> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            while let Some(job) = state.pending.pop_front() {
                if job.generation == current_generation.load(Ordering::Acquire) {
                    state.in_flight = Some((job.generation, job.key));
                    return Some(job);
                }
            }
            if state.closed {
                return None;
            }
            state = self
                .wake
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    pub fn finish_in_flight(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.in_flight = None;
    }

    pub fn close(&self) {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        state.closed = true;
        self.wake.notify_all();
    }

    #[cfg(test)]
    pub fn pop_timeout(&self, timeout: std::time::Duration) -> Option<DecodeJob> {
        let deadline = std::time::Instant::now() + timeout;
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(job) = state.pending.pop_front() {
                state.in_flight = Some((job.generation, job.key));
                return Some(job);
            }
            if state.closed {
                return None;
            }
            let remaining = deadline.saturating_duration_since(std::time::Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (next, result) = self
                .wake
                .wait_timeout(state, remaining)
                .unwrap_or_else(PoisonError::into_inner);
            state = next;
            if result.timed_out() && state.pending.is_empty() {
                return None;
            }
        }
    }
}

impl DecodeWorklist {
    pub fn replace(&self, jobs: Vec<DecodeJob>) {
        self.queue.replace(jobs);
    }
}

impl Drop for DecodeWorklist {
    fn drop(&mut self) {
        self.queue.close();
    }
}

/// Outcome of applying a background decode result to `ImageStore`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DecodeOutcome {
    /// Stale generation, unknown key, or duplicate decode for a non-pending entry.
    Ignored,
    /// Decoded cleanly; `visible` is true when the photo intersects the current viewport (or its
    /// cell size changed from the reservation) and the screen should redraw.
    Ready { visible: bool },
    /// Decoding failed; the caller should record the error for the status line and redraw.
    Failed { key: PhotoKey, reason: String },
}

struct Entry {
    path: PathBuf,
    state: EntryState,
}

enum EntryState {
    Pending {
        dims: (u32, u32),
        size: Size,
    },
    Ready {
        dims: (u32, u32),
        size: Size,
        image: Box<dyn PreparedImage>,
        /// Monotonic access counter for LRU eviction of off-screen decoded images.
        last_used: u64,
        /// True after the image's first intersecting render (when Kitty transmits pixel data).
        transmitted: bool,
        /// True when that initial transmission ran while the terminal pane was unfocused, so
        /// tmux may have dropped the passthrough graphics and `FocusGained` must retransmit it.
        transmitted_while_unfocused: bool,
    },
    Failed,
}

/// Tracks the open chat's inline photo cell reservations, background decode jobs, decoded images,
/// and transmitted Kitty IDs awaiting deletion.
pub struct ImageStore {
    backend: Arc<dyn ImageBackend>,
    chat_id: Option<i64>,
    max_cols: u16,
    generation: Arc<AtomicU64>,
    entries: HashMap<PhotoKey, Entry>,
    /// Visible photo keys from the most recent frame, or `None` before the first frame of this
    /// chat. When set, only visible pending entries are dispatched for decoding.
    visible: Option<HashSet<PhotoKey>>,
    pending_deletes: Vec<u32>,
    terminal_focused: bool,
    max_ready: usize,
    access_tick: u64,
}

impl fmt::Debug for ImageStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageStore")
            .field("chat_id", &self.chat_id)
            .field("max_cols", &self.max_cols)
            .field("generation", &self.current_generation())
            .field("entries", &self.entries.len())
            .field("visible", &self.visible.as_ref().map(HashSet::len))
            .field("pending_deletes", &self.pending_deletes.len())
            .field("terminal_focused", &self.terminal_focused)
            .finish_non_exhaustive()
    }
}

impl ImageStore {
    #[must_use]
    pub fn new(backend: Arc<dyn ImageBackend>) -> Self {
        Self::with_max_ready(backend, MAX_READY_IMAGES)
    }

    #[must_use]
    pub fn with_max_ready(backend: Arc<dyn ImageBackend>, max_ready: usize) -> Self {
        Self {
            backend,
            chat_id: None,
            max_cols: MAX_IMAGE_COLS,
            generation: Arc::new(AtomicU64::new(0)),
            entries: HashMap::new(),
            visible: None,
            pending_deletes: Vec::new(),
            terminal_focused: true,
            max_ready,
            access_tick: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.access_tick = self.access_tick.wrapping_add(1);
        self.access_tick
    }

    /// Updates terminal focus state; gaining focus retransmits only images whose initial
    /// transmission happened while unfocused.
    pub fn set_focused(&mut self, focused: bool) {
        self.terminal_focused = focused;
        if focused {
            self.retransmit_unfocused();
        }
    }

    #[cfg(test)]
    #[must_use]
    pub fn is_focused(&self) -> bool {
        self.terminal_focused
    }

    fn retransmit_unfocused(&mut self) {
        for entry in self.entries.values_mut() {
            if let EntryState::Ready {
                dims,
                size,
                image,
                transmitted_while_unfocused: true,
                ..
            } = &entry.state
            {
                if let Some(id) = image.kitty_id() {
                    self.pending_deletes.push(id);
                }
                entry.state = EntryState::Pending {
                    dims: *dims,
                    size: *size,
                };
            }
        }
    }

    #[must_use]
    pub fn generation_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn bump_generation(&mut self) {
        let next = self.current_generation().wrapping_add(1);
        self.generation.store(next, Ordering::Release);
    }

    /// Records the photo keys intersecting the viewport in the latest frame so decoding stays
    /// focused on on-screen photos and off-screen decode completions can skip redraws.
    pub fn set_visible(&mut self, keys: impl IntoIterator<Item = PhotoKey>) {
        self.visible = Some(keys.into_iter().collect());
        self.evict_lru();
    }

    /// Demotes least-recently-used off-screen `Ready` entries back to `Pending` past `max_ready`,
    /// keeping cell reservations intact and queueing transmitted Kitty IDs for VRAM release.
    fn evict_lru(&mut self) {
        let ready_count = self
            .entries
            .values()
            .filter(|entry| matches!(entry.state, EntryState::Ready { .. }))
            .count();
        if ready_count <= self.max_ready {
            return;
        }
        let to_evict = ready_count - self.max_ready;
        let mut candidates: Vec<(u64, PhotoKey)> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry.state {
                EntryState::Ready { last_used, .. }
                    if !self
                        .visible
                        .as_ref()
                        .is_some_and(|visible| visible.contains(&key)) =>
                {
                    Some((last_used, key))
                }
                _ => None,
            })
            .collect();
        candidates.sort_unstable();
        for (_, key) in candidates.into_iter().take(to_evict) {
            if let Some(entry) = self.entries.get_mut(&key)
                && let EntryState::Ready {
                    dims, size, image, ..
                } = &entry.state
            {
                if let Some(id) = image.kitty_id() {
                    self.pending_deletes.push(id);
                }
                entry.state = EntryState::Pending {
                    dims: *dims,
                    size: *size,
                };
            }
        }
    }

    /// Synchronizes tracked entries against `conversation`, returning any newly failed
    /// `(PhotoKey, reason)` pairs whose preview headers could not be read.
    pub fn sync_conversation(
        &mut self,
        conversation: Option<&ConversationView>,
    ) -> Vec<(PhotoKey, String)> {
        let Some(conversation) = conversation else {
            self.clear();
            return Vec::new();
        };
        if self.chat_id != Some(conversation.chat_id) {
            self.clear();
            self.chat_id = Some(conversation.chat_id);
        }

        let ordered = ready_photo_paths(conversation);
        let active: HashMap<PhotoKey, &Path> = ordered.iter().copied().collect();
        self.prune_inactive(&active);

        let mut failures = Vec::new();
        for (key, path) in ordered {
            if !self.entries.contains_key(&key)
                && let Some(reason) = self.register_ready_photo(key, path)
            {
                failures.push((key, reason));
            }
        }
        failures
    }

    fn prune_inactive(&mut self, active: &HashMap<PhotoKey, &Path>) {
        let mut removed_pending = false;
        self.entries.retain(|key, entry| {
            let keep = active
                .get(key)
                .is_some_and(|path| *path == entry.path.as_path());
            if !keep {
                if matches!(entry.state, EntryState::Pending { .. }) {
                    removed_pending = true;
                }
                if let EntryState::Ready { image, .. } = &entry.state
                    && let Some(id) = image.kitty_id()
                {
                    self.pending_deletes.push(id);
                }
            }
            keep
        });
        if removed_pending {
            self.bump_generation();
        }
    }

    fn register_ready_photo(&mut self, key: PhotoKey, path: &Path) -> Option<String> {
        let font = self.backend.font_size();
        match self.backend.dimensions(path) {
            Ok((0, _) | (_, 0)) => {
                self.entries.insert(
                    key,
                    Entry {
                        path: path.to_path_buf(),
                        state: EntryState::Failed,
                    },
                );
                Some("image has zero dimensions".to_owned())
            }
            Ok(dims) => {
                let size = cell_size(dims, font, (self.max_cols, MAX_IMAGE_ROWS));
                self.entries.insert(
                    key,
                    Entry {
                        path: path.to_path_buf(),
                        state: EntryState::Pending { dims, size },
                    },
                );
                None
            }
            Err(err) => {
                self.entries.insert(
                    key,
                    Entry {
                        path: path.to_path_buf(),
                        state: EntryState::Failed,
                    },
                );
                Some(err.to_string())
            }
        }
    }

    pub fn ensure_max_cols(&mut self, max_cols: u16) {
        if max_cols == self.max_cols {
            return;
        }
        self.max_cols = max_cols;
        self.bump_generation();
        let font = self.backend.font_size();
        for entry in self.entries.values_mut() {
            match &entry.state {
                EntryState::Pending { dims, .. } => {
                    let dims = *dims;
                    let size = cell_size(dims, font, (max_cols, MAX_IMAGE_ROWS));
                    entry.state = EntryState::Pending { dims, size };
                }
                EntryState::Ready { dims, image, .. } => {
                    if let Some(id) = image.kitty_id() {
                        self.pending_deletes.push(id);
                    }
                    let dims = *dims;
                    let size = cell_size(dims, font, (max_cols, MAX_IMAGE_ROWS));
                    entry.state = EntryState::Pending { dims, size };
                }
                EntryState::Failed => {}
            }
        }
    }

    pub fn retransmit(&mut self) {
        self.bump_generation();
        for entry in self.entries.values_mut() {
            match &entry.state {
                EntryState::Pending { .. } | EntryState::Failed => {}
                EntryState::Ready {
                    dims, size, image, ..
                } => {
                    if let Some(id) = image.kitty_id() {
                        self.pending_deletes.push(id);
                    }
                    entry.state = EntryState::Pending {
                        dims: *dims,
                        size: *size,
                    };
                }
            }
        }
    }

    pub fn on_decoded(&mut self, result: DecodeResult) -> DecodeOutcome {
        if result.generation != self.current_generation() {
            return DecodeOutcome::Ignored;
        }
        let (dims, old_size) = match self.entries.get(&result.key).map(|entry| &entry.state) {
            Some(EntryState::Pending { dims, size, .. }) => (*dims, *size),
            _ => return DecodeOutcome::Ignored,
        };
        match result.result {
            Ok(image) => {
                let size = image.size();
                let last_used = self.next_tick();
                if let Some(entry) = self.entries.get_mut(&result.key) {
                    entry.state = EntryState::Ready {
                        dims,
                        size,
                        image,
                        last_used,
                        transmitted: false,
                        transmitted_while_unfocused: false,
                    };
                }
                self.evict_lru();
                let visible = size != old_size
                    || self
                        .visible
                        .as_ref()
                        .is_none_or(|keys| keys.contains(&result.key));
                DecodeOutcome::Ready { visible }
            }
            Err(err) => {
                if let Some(entry) = self.entries.get_mut(&result.key) {
                    entry.state = EntryState::Failed;
                }
                DecodeOutcome::Failed {
                    key: result.key,
                    reason: err.to_string(),
                }
            }
        }
    }

    #[must_use]
    pub fn reserved_size(&self, key: PhotoKey) -> Option<Size> {
        match self.entries.get(&key).map(|entry| &entry.state) {
            Some(EntryState::Pending { size, .. } | EntryState::Ready { size, .. }) => Some(*size),
            Some(EntryState::Failed) | None => None,
        }
    }

    #[must_use]
    pub fn failed(&self, key: PhotoKey) -> bool {
        matches!(
            self.entries.get(&key).map(|entry| &entry.state),
            Some(EntryState::Failed)
        )
    }

    pub fn render(&mut self, key: PhotoKey, area: Rect, pos: (i16, i16), buf: &mut Buffer) {
        let Some(EntryState::Ready {
            image,
            last_used,
            transmitted,
            transmitted_while_unfocused,
            ..
        }) = self.entries.get_mut(&key).map(|entry| &mut entry.state)
        else {
            return;
        };
        if visible_image_rect(area, pos, image.size(), *buf.area()).is_none() {
            return;
        }
        self.access_tick = self.access_tick.wrapping_add(1);
        *last_used = self.access_tick;
        image.render(area, pos, buf);
        if !*transmitted {
            *transmitted = true;
            if !self.terminal_focused {
                *transmitted_while_unfocused = true;
            }
        }
    }

    /// Returns all currently visible pending photos (or all pending photos before the first frame
    /// of this chat), ordered newest message first and attachment index ascending, without marking
    /// them permanently queued so scrolled-past jobs dropped from the worklist re-enqueue on return.
    #[must_use]
    pub fn visible_pending_jobs(&self) -> Vec<DecodeJob> {
        let generation = self.current_generation();
        let mut keys: Vec<PhotoKey> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry.state {
                EntryState::Pending { size, .. }
                    if size.width > 0
                        && size.height > 0
                        && self
                            .visible
                            .as_ref()
                            .is_none_or(|visible| visible.contains(&key)) =>
                {
                    Some(key)
                }
                EntryState::Pending { .. } | EntryState::Ready { .. } | EntryState::Failed => None,
            })
            .collect();
        keys.sort_by_key(|&(message_id, index)| (Reverse(message_id), index));
        keys.into_iter()
            .filter_map(|key| {
                let entry = self.entries.get(&key)?;
                let EntryState::Pending { size, .. } = entry.state else {
                    return None;
                };
                Some(DecodeJob {
                    generation,
                    key,
                    path: entry.path.clone(),
                    target: size,
                })
            })
            .collect()
    }

    pub fn take_delete_escape(&mut self) -> Option<String> {
        if self.pending_deletes.is_empty() {
            return None;
        }
        let mut ids = std::mem::take(&mut self.pending_deletes);
        ids.sort_unstable();
        self.backend.delete_escape(&ids)
    }

    pub fn clear(&mut self) {
        self.bump_generation();
        for entry in self.entries.values() {
            if let EntryState::Ready { image, .. } = &entry.state
                && let Some(id) = image.kitty_id()
            {
                self.pending_deletes.push(id);
            }
        }
        self.entries.clear();
        self.visible = None;
        self.chat_id = None;
    }
}

fn ready_photo_paths(conversation: &ConversationView) -> Vec<(PhotoKey, &Path)> {
    let mut ordered = Vec::new();
    for message in &conversation.messages {
        if message.body == Body::Unsent {
            continue;
        }
        let MessageKey::Row(message_id) = message.key else {
            continue;
        };
        for (index, attachment) in message.attachments.iter().enumerate() {
            if attachment.kind == AttachmentKind::Photo
                && let PreviewState::Ready(path) = &attachment.preview
            {
                ordered.push(((message_id, index), path.as_path()));
            }
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};

    use image::{ImageFormat, Rgb, RgbImage};
    use ratatui::buffer::Buffer;
    use ratatui::layout::{Rect, Size};
    use ratatui_image::{FontSize, Resize};
    use tapback_core::session::{AttachmentKind, PreviewState};

    use super::*;
    use crate::test_support::{FakeImageBackend, conversation, message, photo};

    #[test]
    fn cell_size_preserves_aspect_ratio_and_bounds() {
        let font = (10, 20);
        let max = (MAX_IMAGE_COLS, MAX_IMAGE_ROWS);

        assert_eq!(cell_size((1024, 768), font, max), Size::new(36, 14));
        assert_eq!(cell_size((768, 1024), font, max), Size::new(21, 14));
        assert_eq!(cell_size((100, 100), font, max), Size::new(10, 5));
        assert_eq!(cell_size((1024, 768), font, (18, 14)), Size::new(18, 7));

        // Matches ratatui-image's `Resize::Fit(None)` across representative aspect ratios.
        for (px_w, px_h) in [(1024, 768), (768, 1024), (100, 100), (1600, 400), (1, 1)] {
            for (max_w, max_h) in [(36, 14), (18, 14), (1, 14)] {
                let img = DynamicImage::ImageRgb8(RgbImage::new(px_w, px_h));
                let expected = Resize::Fit(None).size_for(
                    &img,
                    FontSize::new(font.0, font.1),
                    Size::new(max_w, max_h),
                );
                assert_eq!(
                    cell_size((px_w, px_h), font, (max_w, max_h)),
                    expected,
                    "px=({px_w}, {px_h}) max=({max_w}, {max_h})"
                );
            }
        }

        for zero in [
            ((0, 768), font, max),
            ((1024, 0), font, max),
            ((1024, 768), (0, 20), max),
            ((1024, 768), (10, 0), max),
            ((1024, 768), font, (0, 14)),
            ((1024, 768), font, (36, 0)),
        ] {
            assert_eq!(cell_size(zero.0, zero.1, zero.2), Size::new(0, 0));
        }
    }

    #[test]
    fn kitty_delete_sequence_wraps_for_tmux_and_targets_ids_only() {
        assert_eq!(kitty_delete_sequence(&[], false), None);
        assert_eq!(kitty_delete_sequence(&[], true), None);
        assert_eq!(kitty_delete_sequence(&[0], false), None);

        let bare = kitty_delete_sequence(&[42, 7], false).expect("non-empty delete sequence");
        assert_eq!(
            bare,
            "\x1b_Ga=d,d=I,i=42,q=2\x1b\\\x1b_Ga=d,d=I,i=7,q=2\x1b\\"
        );
        assert!(!bare.contains("d=a"));
        assert!(!bare.contains("d=A"));

        let tmux = kitty_delete_sequence(&[42], true).expect("tmux delete sequence");
        assert_eq!(tmux, "\x1bPtmux;\x1b\x1b_Ga=d,d=I,i=42,q=2\x1b\x1b\\\x1b\\");
        assert!(!tmux.contains("d=a"));
        assert!(!tmux.contains("d=A"));
    }

    fn decode_job(store: &mut ImageStore, backend: &Arc<FakeImageBackend>, job: &DecodeJob) {
        let prepared = backend.prepare(&job.path, job.target).unwrap();
        assert!(matches!(
            store.on_decoded(DecodeResult {
                generation: job.generation,
                key: job.key,
                result: Ok(prepared),
            }),
            DecodeOutcome::Ready { .. }
        ));
    }

    #[test]
    fn image_store_lifecycle_and_kitty_deletes() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend.clone());
        let generation = store.generation_counter();
        let path = PathBuf::from("/tmp/fake-preview.jpg");

        let mut att = photo("IMG_0001.HEIC");
        att.preview = PreviewState::Ready(path.clone());
        let mut loading = photo("IMG_0002.HEIC");
        loading.preview = PreviewState::Loading;
        let mut msg = message(10, "");
        msg.attachments = vec![att, loading];
        let conv = conversation(1, vec![msg]);

        let key: PhotoKey = (10, 0);
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        assert_eq!(store.reserved_size(key), Some(Size::new(20, 6)));
        assert_eq!(store.reserved_size((10, 1)), None);

        let jobs = store.visible_pending_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, key);
        assert_eq!(jobs[0].path, path);
        assert_eq!(jobs[0].target, Size::new(20, 6));
        assert_eq!(jobs[0].generation, generation.load(Ordering::Acquire));

        decode_job(&mut store, &backend, &jobs[0]);
        assert_eq!(store.reserved_size(key), Some(Size::new(20, 6)));

        // Untransmitted image (including off-screen render) produces no delete escape.
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        store.render(key, area, (0, 10), &mut buf);
        store.retransmit();
        assert_eq!(store.take_delete_escape(), None);
        assert_eq!(store.reserved_size(key), Some(Size::new(20, 6)));

        let jobs2 = store.visible_pending_jobs();
        assert_eq!(jobs2.len(), 1);
        assert!(jobs2[0].generation > jobs[0].generation);

        // Stale generation result is discarded.
        let stale = backend.prepare(&jobs[0].path, jobs[0].target).unwrap();
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: jobs[0].generation,
                key,
                result: Ok(stale),
            }),
            DecodeOutcome::Ignored
        );

        decode_job(&mut store, &backend, &jobs2[0]);

        // Render intersecting buffer marks it transmitted, so retransmit emits delete.
        store.render(key, area, (0, 0), &mut buf);
        assert_eq!(buf[(0, 0)].symbol(), "▓");
        store.retransmit();
        let esc = store.take_delete_escape().expect("transmitted delete");
        assert!(esc.contains("a=d,d=I,i="), "{esc}");
        assert_eq!(store.take_delete_escape(), None);

        // Re-decode, render, then shrink max_cols -> deletes old id and re-queues smaller target.
        let jobs3 = store.visible_pending_jobs();
        decode_job(&mut store, &backend, &jobs3[0]);
        store.render(key, area, (0, 0), &mut buf);
        store.ensure_max_cols(10);
        store.ensure_max_cols(10);
        assert!(
            store
                .take_delete_escape()
                .is_some_and(|e| e.contains("a=d,d=I,i="))
        );
        let jobs4 = store.visible_pending_jobs();
        assert_eq!(jobs4.len(), 1);
        assert_eq!(jobs4[0].target, Size::new(10, 3));

        // Re-decode, render, then close chat -> deletes id and clears reservation.
        decode_job(&mut store, &backend, &jobs4[0]);
        store.render(key, area, (0, 0), &mut buf);
        assert_eq!(store.sync_conversation(None), []);
        assert_eq!(store.reserved_size(key), None);
        assert!(
            store
                .take_delete_escape()
                .is_some_and(|e| e.contains("a=d,d=I,i="))
        );

        // Switching chats also clears previous chat and deletes transmitted images.
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        let jobs5 = store.visible_pending_jobs();
        decode_job(&mut store, &backend, &jobs5[0]);
        store.render(key, area, (0, 0), &mut buf);
        let other = conversation(2, Vec::new());
        assert_eq!(store.sync_conversation(Some(&other)), []);
        assert_eq!(store.reserved_size(key), None);
        assert!(store.take_delete_escape().is_some());
    }

    #[test]
    fn corrupt_or_missing_preview_fails_cleanly() {
        let dir = tempfile::tempdir().unwrap();
        let valid_jpg = dir.path().join("valid.jpg");
        RgbImage::from_pixel(64, 48, Rgb([10, 20, 30]))
            .save_with_format(&valid_jpg, ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(read_jpeg_dimensions(&valid_jpg).unwrap(), (64, 48));

        let bad_jpg = dir.path().join("corrupt.jpg");
        std::fs::write(&bad_jpg, b"\xff\xd8\xffgarbage").unwrap();
        assert!(read_jpeg_dimensions(&bad_jpg).is_err());
        assert!(read_jpeg_dimensions(&dir.path().join("missing.jpg")).is_err());
        assert!(decode_jpeg(&bad_jpg).is_err());

        let backend = Arc::new(FakeImageBackend::new());
        backend.set_dimensions(&bad_jpg, Err("truncated jpeg header"));
        let decode_bad = dir.path().join("decode_bad.jpg");
        backend.set_prepare_error(&decode_bad, "corrupt scan data");
        let zero_dims = dir.path().join("zero_dims.jpg");
        backend.set_dimensions(&zero_dims, Ok((0, 100)));

        let mut att1 = photo("bad1.jpg");
        att1.preview = PreviewState::Ready(bad_jpg);
        let mut att2 = photo("bad2.jpg");
        att2.preview = PreviewState::Ready(decode_bad);
        let mut att3 = photo("zero.jpg");
        att3.preview = PreviewState::Ready(zero_dims);
        let mut file_att = photo("doc.pdf");
        file_att.kind = AttachmentKind::File;

        let mut msg = message(20, "");
        msg.attachments = vec![att1, att2, att3, file_att];
        let conv = conversation(2, vec![msg]);

        let mut store = ImageStore::new(backend.clone());
        let failures = store.sync_conversation(Some(&conv));
        assert_eq!(failures.len(), 2);
        assert_eq!(failures[0].0, (20, 0));
        assert!(failures[0].1.contains("truncated jpeg header"));
        assert_eq!(failures[1].0, (20, 2));
        assert!(store.failed((20, 0)));
        assert!(store.failed((20, 2)));
        assert_eq!(store.reserved_size((20, 0)), None);
        assert_eq!(store.reserved_size((20, 2)), None);

        // Second sync for the same conversation does not repeat dimension failures.
        assert_eq!(store.sync_conversation(Some(&conv)), []);

        let jobs = store.visible_pending_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].key, (20, 1));
        assert_eq!(store.reserved_size((20, 1)), Some(Size::new(20, 6)));

        let Err(err) = backend.prepare(&jobs[0].path, jobs[0].target) else {
            panic!("expected prepare error");
        };
        let failed = store.on_decoded(DecodeResult {
            generation: jobs[0].generation,
            key: (20, 1),
            result: Err(err),
        });
        assert!(
            matches!(failed, DecodeOutcome::Failed { key: (20, 1), ref reason } if reason.contains("corrupt scan data"))
        );
        assert!(store.failed((20, 1)));
        assert_eq!(store.reserved_size((20, 1)), None);
    }

    #[test]
    fn prepare_kitty_and_render_transmits_only_on_intersection() {
        let img = DynamicImage::ImageRgb8(RgbImage::from_pixel(100, 100, Rgb([10, 20, 30])));
        let mut prepared = prepare_kitty(
            &img,
            Size::new(10, 5),
            FontSize::new(10, 20),
            77,
            false,
            false,
            false,
        )
        .expect("prepare kitty without picker");
        assert_eq!(prepared.size(), Size::new(10, 5));
        assert_eq!(prepared.kitty_id(), None);

        let area = Rect::new(0, 0, 20, 10);
        let mut buf = Buffer::empty(area);

        // Out-of-bounds positions (top, bottom, left, right) do not transmit or panic.
        for pos in [(0, -5), (0, 10), (-10, 0), (20, 0)] {
            prepared.render(area, pos, &mut buf);
            assert_eq!(prepared.kitty_id(), None, "pos={pos:?}");
        }

        // Clipped but intersecting render transmits and writes kitty placeholders.
        prepared.render(area, (2, -2), &mut buf);
        assert_eq!(prepared.kitty_id(), Some(77));
        assert!(buf[(2, 0)].symbol().contains('\u{10EEEE}'));
    }

    #[test]
    fn next_kitty_id_skips_zero_and_wraps() {
        let seed = random_nonzero_u32();
        assert_ne!(seed, 0);

        let counter = AtomicU32::new(u32::MAX);
        assert_eq!(next_kitty_id(&counter), u32::MAX);
        assert_eq!(next_kitty_id(&counter), 1);
        assert_eq!(next_kitty_id(&counter), 2);
    }

    #[test]
    fn zero_max_cols_defers_decode_until_widened() {
        let backend = Arc::new(FakeImageBackend::new().with_tmux(true));
        let mut store = ImageStore::new(backend.clone());
        store.ensure_max_cols(0);

        let mut att = photo("IMG.JPG");
        att.preview = PreviewState::Ready(PathBuf::from("/tmp/p.jpg"));
        let mut msg = message(1, "");
        msg.attachments.push(att);
        let conv = conversation(1, vec![msg]);

        assert_eq!(store.sync_conversation(Some(&conv)), []);
        assert_eq!(store.reserved_size((1, 0)), Some(Size::new(0, 0)));
        assert_eq!(store.visible_pending_jobs(), []);

        store.ensure_max_cols(36);
        let jobs = store.visible_pending_jobs();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].target, Size::new(20, 6));

        // Removing a pending entry drops its job and bumps generation.
        let before_gen = store.generation_counter().load(Ordering::Acquire);
        let empty = conversation(1, Vec::new());
        assert_eq!(store.sync_conversation(Some(&empty)), []);
        assert!(store.generation_counter().load(Ordering::Acquire) > before_gen);
        assert_eq!(store.reserved_size((1, 0)), None);
        assert_eq!(backend.prepare_calls(), []);
    }

    #[test]
    fn edge_cases_local_messages_removed_ready_and_debug_formatting() {
        let backend = Arc::new(
            FakeImageBackend::default()
                .with_font((8, 16))
                .with_dims((160, 80)),
        );
        let mut store = ImageStore::new(backend.clone());
        let dir = tempfile::tempdir().unwrap();
        let bad_path = dir.path().join("bad.jpg");
        backend.set_dimensions(&bad_path, Err("missing"));
        let good_path = dir.path().join("good.jpg");

        let mut bad_att = photo("bad.jpg");
        bad_att.preview = PreviewState::Ready(bad_path);
        let mut good_att = photo("good.jpg");
        good_att.preview = PreviewState::Ready(good_path);
        let mut ready_msg = message(1, "");
        ready_msg.attachments = vec![bad_att, good_att];

        let mut local_msg = message(2, "sending");
        local_msg.key = tapback_core::session::MessageKey::Local(99);

        let conv = conversation(7, vec![ready_msg, local_msg]);
        let failures = store.sync_conversation(Some(&conv));
        assert_eq!(failures.len(), 1);
        assert!(format!("{store:?}").contains("ImageStore"));

        let jobs = store.visible_pending_jobs();
        assert_eq!(jobs.len(), 1);
        let job_debug = format!("{:?}", jobs[0]);
        assert!(job_debug.contains("DecodeJob"), "{job_debug}");
        assert!(!job_debug.contains("good.jpg"), "{job_debug}");
        let prepared = backend.prepare(&jobs[0].path, jobs[0].target).unwrap();
        let result = DecodeResult {
            generation: jobs[0].generation,
            key: jobs[0].key,
            result: Ok(prepared),
        };
        assert!(format!("{result:?}").contains("DecodeResult"));
        assert_eq!(
            store.on_decoded(result),
            DecodeOutcome::Ready { visible: true }
        );

        // Duplicate decode result for an already-Ready entry is ignored.
        let dup = backend.prepare(&jobs[0].path, jobs[0].target).unwrap();
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: jobs[0].generation,
                key: jobs[0].key,
                result: Ok(dup),
            }),
            DecodeOutcome::Ignored
        );

        // Render and resize with both Ready and Failed entries present.
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        store.render((1, 1), area, (0, 0), &mut buf);
        store.ensure_max_cols(12);
        assert!(store.take_delete_escape().is_some());
        let resized_jobs = store.visible_pending_jobs();
        assert_eq!(resized_jobs.len(), 1);
        decode_job(&mut store, &backend, &resized_jobs[0]);
        store.render((1, 1), area, (0, 0), &mut buf);

        // Removing a rendered Ready message queues its kitty delete on sync_conversation.
        let pruned = conversation(7, Vec::new());
        assert_eq!(store.sync_conversation(Some(&pruned)), []);
        assert!(store.take_delete_escape().is_some());
    }

    #[test]
    fn error_conversions_preserve_io_and_wrap_image_errors() {
        let io_err = image::ImageError::IoError(io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(image_error_to_io(io_err).kind(), io::ErrorKind::NotFound);

        let ratatui_io = ratatui_error_to_io(ratatui_image::errors::Errors::Io(io::Error::from(
            io::ErrorKind::PermissionDenied,
        )));
        assert_eq!(ratatui_io.kind(), io::ErrorKind::PermissionDenied);

        let ratatui_img = ratatui_error_to_io(ratatui_image::errors::Errors::Image(
            image::ImageError::IoError(io::Error::from(io::ErrorKind::UnexpectedEof)),
        ));
        assert_eq!(ratatui_img.kind(), io::ErrorKind::UnexpectedEof);

        let ratatui_other =
            ratatui_error_to_io(ratatui_image::errors::Errors::Sixel("bad".to_owned()));
        assert!(ratatui_other.to_string().contains("bad"));
    }

    #[test]
    fn unsent_messages_with_ready_photos_are_ignored() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend);
        let path = PathBuf::from("/tmp/unsent-photo.jpg");

        let mut att = photo("IMG_UNSENT.JPG");
        att.preview = PreviewState::Ready(path);
        let mut unsent = message(42, "");
        unsent.body = Body::Unsent;
        unsent.attachments.push(att);

        let conv = conversation(3, vec![unsent]);
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        assert_eq!(store.reserved_size((42, 0)), None);
        assert_eq!(store.visible_pending_jobs(), []);
    }

    #[test]
    fn take_delete_escape_sorts_kitty_ids() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend.clone());
        let mut msg = message(1, "");
        for name in ["a.jpg", "b.jpg", "c.jpg"] {
            let mut att = photo(name);
            att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            msg.attachments.push(att);
        }
        let conv = conversation(1, vec![msg]);
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        for job in store.visible_pending_jobs() {
            decode_job(&mut store, &backend, &job);
        }

        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        // Render in reverse order so allocated Kitty IDs are 1 (c), 2 (b), 3 (a).
        store.render((1, 2), area, (0, 0), &mut buf);
        store.render((1, 1), area, (0, 0), &mut buf);
        store.render((1, 0), area, (0, 0), &mut buf);

        store.clear();
        assert_eq!(
            store.take_delete_escape(),
            kitty_delete_sequence(&[1, 2, 3], false)
        );
    }

    #[test]
    fn visible_pending_jobs_decodes_visible_photos_only_and_newest_first() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend.clone());
        let make_msg = |id: i64, names: &[&str]| {
            let mut m = message(id, "");
            m.attachments = names
                .iter()
                .map(|name| {
                    let mut att = photo(name);
                    att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
                    att
                })
                .collect();
            m
        };
        let conv = conversation(
            1,
            vec![
                make_msg(10, &["old.jpg"]),
                make_msg(20, &["mid-a.jpg", "mid-b.jpg"]),
                make_msg(30, &["new.jpg"]),
            ],
        );
        assert_eq!(store.sync_conversation(Some(&conv)), []);

        // With visible viewport set to messages 20 and 30, off-screen message 10 is not queued,
        // and visible jobs are ordered newest message first then attachment index ascending.
        store.set_visible([(20, 0), (20, 1), (30, 0)]);
        let visible_jobs = store.visible_pending_jobs();
        let visible_keys: Vec<PhotoKey> = visible_jobs.iter().map(|job| job.key).collect();
        assert_eq!(visible_keys, [(30, 0), (20, 0), (20, 1)]);

        // Scrolling up makes message 10 visible and queues it; meanwhile an in-flight job
        // for now-off-screen message 30 finishes with `visible: false`.
        store.set_visible([(10, 0)]);
        let scrolled_jobs = store.visible_pending_jobs();
        assert_eq!(
            scrolled_jobs.iter().map(|job| job.key).collect::<Vec<_>>(),
            [(10, 0)]
        );

        let prepared_30 = backend
            .prepare(&visible_jobs[0].path, visible_jobs[0].target)
            .unwrap();
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: visible_jobs[0].generation,
                key: (30, 0),
                result: Ok(prepared_30),
            }),
            DecodeOutcome::Ready { visible: false }
        );

        let prepared_10 = backend
            .prepare(&scrolled_jobs[0].path, scrolled_jobs[0].target)
            .unwrap();
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: scrolled_jobs[0].generation,
                key: (10, 0),
                result: Ok(prepared_10),
            }),
            DecodeOutcome::Ready { visible: true }
        );

        // Before any viewport is set (e.g. a new chat before first draw), all pending photos are
        // ordered newest message first, attachment index ascending.
        let other = conversation(
            2,
            vec![
                make_msg(1, &["a.jpg"]),
                make_msg(2, &["b0.jpg", "b1.jpg"]),
                make_msg(3, &["c.jpg"]),
            ],
        );
        assert_eq!(store.sync_conversation(Some(&other)), []);
        let keys: Vec<PhotoKey> = store
            .visible_pending_jobs()
            .into_iter()
            .map(|job| job.key)
            .collect();
        assert_eq!(keys, [(3, 0), (2, 0), (2, 1), (1, 0)]);
    }

    #[test]
    fn focus_gain_retransmits_only_images_transmitted_while_unfocused() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend.clone());
        let make_msg = |id: i64, name: &str| {
            let mut m = message(id, "");
            let mut att = photo(name);
            att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            m.attachments.push(att);
            m
        };
        let conv = conversation(
            1,
            vec![
                make_msg(10, "focused.jpg"),
                make_msg(11, "unfocused.jpg"),
                make_msg(12, "offscreen.jpg"),
            ],
        );
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        for job in store.visible_pending_jobs() {
            decode_job(&mut store, &backend, &job);
        }

        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);

        // Render (10, 0) while focused (first transmission while focused).
        store.render((10, 0), area, (0, 0), &mut buf);

        // Focus lost then regained without any new transmissions: 0 deletes, 0 re-decodes.
        store.set_focused(false);
        // Re-rendering an already-transmitted image while unfocused does not mark it unfocused.
        store.render((10, 0), area, (0, 0), &mut buf);
        store.set_focused(true);
        assert_eq!(store.take_delete_escape(), None);
        assert_eq!(store.visible_pending_jobs(), []);

        // Focus lost: (11, 0) transmits while unfocused; (12, 0) is rendered off-screen (no transmit).
        store.set_focused(false);
        store.render((10, 0), area, (0, 0), &mut buf);
        store.render((11, 0), area, (0, 0), &mut buf);
        store.render((12, 0), area, (0, 20), &mut buf);

        // Focus gained: ONLY (11, 0) is deleted and re-queued; (10, 0) and (12, 0) stay untouched.
        store.set_focused(true);
        let del = store
            .take_delete_escape()
            .expect("delete only unfocused photo");
        // Jobs were decoded newest-first: (12, 0) -> id 1, (11, 0) -> id 2, (10, 0) -> id 3.
        assert_eq!(del, kitty_delete_sequence(&[2], false).unwrap());
        let jobs = store.visible_pending_jobs();
        assert_eq!(
            jobs.iter().map(|job| job.key).collect::<Vec<_>>(),
            [(11, 0)]
        );

        // Re-decode and transmit (11, 0) while focused; a subsequent focus cycle is a no-op.
        decode_job(&mut store, &backend, &jobs[0]);
        store.render((11, 0), area, (0, 0), &mut buf);
        store.set_focused(false);
        store.set_focused(true);
        assert_eq!(store.take_delete_escape(), None);
        assert_eq!(store.visible_pending_jobs(), []);
    }

    fn jpeg_with_exif_orientation(width: u32, height: u32, orientation: Option<u8>) -> Vec<u8> {
        use std::io::Cursor;

        // Paint a 16x16 quadrant-colored image so JPEG 4:2:0 subsampling keeps each corner's color
        // distinct after rotation.
        let mut img = image::RgbImage::from_pixel(width, height, image::Rgb([20, 20, 20]));
        for y in 0..(height / 2) {
            for x in 0..(width / 2) {
                img.put_pixel(x, y, image::Rgb([230, 30, 30]));
            }
        }
        let mut raw = Vec::new();
        DynamicImage::ImageRgb8(img)
            .write_to(&mut Cursor::new(&mut raw), ImageFormat::Jpeg)
            .unwrap();
        assert_eq!(&raw[..2], &[0xFF, 0xD8]);
        let Some(orient) = orientation else {
            return raw;
        };
        let app1: [u8; 36] = [
            0xFF, 0xE1, // APP1
            0x00, 0x22, // length = 34 (2 + 6 + 8 + 2 + 12 + 4)
            b'E', b'x', b'i', b'f', 0x00, 0x00, // Exif header
            b'M', b'M', 0x00, 0x2A, 0x00, 0x00, 0x00, 0x08, // TIFF big-endian, IFD0 @ 8
            0x00, 0x01, // 1 IFD entry
            0x01, 0x12, // Tag 0x0112 = Orientation
            0x00, 0x03, // Type SHORT
            0x00, 0x00, 0x00, 0x01, // Count 1
            0x00, orient, 0x00, 0x00, // Value (big-endian u16 in first 2 bytes)
            0x00, 0x00, 0x00, 0x00, // Next IFD offset = 0
        ];
        let mut out = Vec::with_capacity(raw.len() + app1.len());
        out.extend_from_slice(&raw[..2]);
        out.extend_from_slice(&app1);
        out.extend_from_slice(&raw[2..]);
        out
    }

    #[test]
    fn exif_orientation_is_applied_to_jpeg_dimensions_and_decoded_pixels() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, orient: Option<u8>| {
            let path = dir.path().join(name);
            std::fs::write(&path, jpeg_with_exif_orientation(32, 16, orient)).unwrap();
            path
        };

        // Plain JPEG (no EXIF): stays 32x16 with red top-left quadrant.
        let plain = write("plain.jpg", None);
        assert_eq!(read_jpeg_dimensions(&plain).unwrap(), (32, 16));
        let img = decode_jpeg(&plain).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (32, 16));
        assert!(img.get_pixel(2, 2)[0] > 180);

        // EXIF 6 (Rotate90 CW): 32x16 becomes 16x32 and red top-left moves to top-right.
        let rot90 = write("rot90.jpg", Some(6));
        assert_eq!(read_jpeg_dimensions(&rot90).unwrap(), (16, 32));
        let img = decode_jpeg(&rot90).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (16, 32));
        assert!(img.get_pixel(13, 2)[0] > 180, "expected red at top-right");
        assert!(img.get_pixel(2, 2)[0] < 80, "expected dark at top-left");

        // EXIF 3 (Rotate180): stays 32x16 and red top-left moves to bottom-right.
        let rot180 = write("rot180.jpg", Some(3));
        assert_eq!(read_jpeg_dimensions(&rot180).unwrap(), (32, 16));
        let img = decode_jpeg(&rot180).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (32, 16));
        assert!(
            img.get_pixel(29, 13)[0] > 180,
            "expected red at bottom-right"
        );

        // EXIF 8 (Rotate270 CW): 32x16 becomes 16x32 and red top-left moves to bottom-left.
        let rot270 = write("rot270.jpg", Some(8));
        assert_eq!(read_jpeg_dimensions(&rot270).unwrap(), (16, 32));
        let img = decode_jpeg(&rot270).unwrap().to_rgb8();
        assert_eq!(img.dimensions(), (16, 32));
        assert!(img.get_pixel(2, 29)[0] > 180, "expected red at bottom-left");

        // Compressed Kitty transmit emits `o=z,` and stays smaller than uncompressed RGBA.
        let sample = decode_jpeg(&plain).unwrap();
        let mut raw_kitty = prepare_kitty(
            &sample,
            Size::new(10, 5),
            (8, 16).into(),
            7,
            true,
            false,
            false,
        )
        .unwrap();
        let mut z_kitty = prepare_kitty(
            &sample,
            Size::new(10, 5),
            (8, 16).into(),
            8,
            true,
            true,
            false,
        )
        .unwrap();
        let area = Rect::new(0, 0, 10, 5);
        let mut raw_buf = Buffer::empty(area);
        let mut z_buf = Buffer::empty(area);
        raw_kitty.render(area, (0, 0), &mut raw_buf);
        z_kitty.render(area, (0, 0), &mut z_buf);
        let raw_sym = raw_buf[(0, 0)].symbol();
        let z_sym = z_buf[(0, 0)].symbol();
        assert!(z_sym.contains("o=z,"), "missing zlib flag in {z_sym}");
        assert!(
            z_sym.len() < raw_sym.len(),
            "compressed ({}) should be smaller than raw ({})",
            z_sym.len(),
            raw_sym.len()
        );
    }

    #[test]
    fn lru_evicts_oldest_offscreen_ready_images_and_releases_kitty_vram() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::with_max_ready(backend.clone(), 2);
        let make_msg = |id: i64, name: &str| {
            let mut m = message(id, "");
            let mut att = photo(name);
            att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            m.attachments.push(att);
            m
        };
        let conv = conversation(
            1,
            vec![
                make_msg(10, "a.jpg"),
                make_msg(20, "b.jpg"),
                make_msg(30, "c.jpg"),
            ],
        );
        assert_eq!(store.sync_conversation(Some(&conv)), []);
        let reserved_20 = store.reserved_size((20, 0)).expect("reserved size");

        // Decode and transmit (10, 0) then (20, 0): Kitty IDs 1 and 2.
        store.set_visible([(10, 0)]);
        for job in store.visible_pending_jobs() {
            decode_job(&mut store, &backend, &job);
        }
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        store.render((10, 0), area, (0, 0), &mut buf);

        store.set_visible([(20, 0)]);
        for job in store.visible_pending_jobs() {
            decode_job(&mut store, &backend, &job);
        }
        store.render((20, 0), area, (0, 0), &mut buf);

        // Render (10, 0) again so (20, 0) becomes least-recently-used.
        store.set_visible([(10, 0)]);
        store.render((10, 0), area, (0, 0), &mut buf);
        assert_eq!(store.take_delete_escape(), None);

        // Scroll to (30, 0) and decode it: cap is 2, so off-screen LRU (20, 0) (Kitty ID 2) evicts.
        store.set_visible([(30, 0)]);
        for job in store.visible_pending_jobs() {
            decode_job(&mut store, &backend, &job);
        }
        assert_eq!(
            store.take_delete_escape(),
            kitty_delete_sequence(&[2], false)
        );
        assert_eq!(
            store.reserved_size((20, 0)),
            Some(reserved_20),
            "eviction keeps layout cell reservation"
        );

        // (10, 0) stays Ready without re-decoding; (20, 0) re-queues when scrolled back into view.
        store.set_visible([(10, 0), (20, 0)]);
        let jobs = store.visible_pending_jobs();
        assert_eq!(
            jobs.iter().map(|job| job.key).collect::<Vec<_>>(),
            [(20, 0)]
        );
    }

    #[test]
    fn lru_never_evicts_currently_visible_images_and_evicts_on_scroll() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::with_max_ready(backend.clone(), 2);
        let make_msg = |id: i64, name: &str| {
            let mut m = message(id, "");
            let mut att = photo(name);
            att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            m.attachments.push(att);
            m
        };
        let conv = conversation(
            1,
            vec![
                make_msg(10, "a.jpg"),
                make_msg(20, "b.jpg"),
                make_msg(30, "c.jpg"),
            ],
        );
        assert_eq!(store.sync_conversation(Some(&conv)), []);

        // All 3 visible simultaneously: none are evicted past cap 2 while on screen.
        store.set_visible([(10, 0), (20, 0), (30, 0)]);
        let jobs = store.visible_pending_jobs();
        // Newest-first: (30, 0) -> id 1, (20, 0) -> id 2, (10, 0) -> id 3.
        for job in &jobs {
            decode_job(&mut store, &backend, job);
        }
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        // Render in order 10, 20, 30 so (10, 0) (id 3) is oldest used.
        store.render((10, 0), area, (0, 0), &mut buf);
        store.render((20, 0), area, (0, 0), &mut buf);
        store.render((30, 0), area, (0, 0), &mut buf);
        assert_eq!(store.take_delete_escape(), None);

        // Scrolling so only (30, 0) is visible immediately evicts oldest off-screen (10, 0) (id 3).
        store.set_visible([(30, 0)]);
        assert_eq!(
            store.take_delete_escape(),
            kitty_delete_sequence(&[3], false)
        );
        // (20, 0) and (30, 0) remain Ready (2 <= cap).
        store.set_visible([(20, 0), (30, 0)]);
        assert_eq!(store.visible_pending_jobs(), []);
    }

    #[test]
    fn decode_queue_replaces_pending_with_visible_and_skips_in_flight_and_stale() {
        let (worklist, queue) = DecodeQueue::pair();
        let generation = AtomicU64::new(1);
        let job = |gen_id: u64, msg_id: i64| DecodeJob {
            generation: gen_id,
            key: (msg_id, 0),
            path: PathBuf::from(format!("/tmp/m{msg_id}.jpg")),
            target: Size::new(10, 5),
        };

        // Frame 1 queues photos 30, 20, 10; worker starts decoding 30 (in-flight).
        worklist.replace(vec![job(1, 30), job(1, 20), job(1, 10)]);
        let first = queue.pop(&generation).expect("first visible job");
        assert_eq!(first.key, (30, 0));

        // Same-viewport redraw while 30 is in-flight does not re-queue 30.
        worklist.replace(vec![job(1, 30), job(1, 20), job(1, 10)]);

        // Fast scroll to photo 2 and 1 replaces pending 20/10 with 2/1 while 30 is still in-flight.
        worklist.replace(vec![job(1, 2), job(1, 1)]);
        queue.finish_in_flight();

        // Worker immediately gets newly visible 2, NOT dropped off-screen 20 or 10.
        let second = queue.pop(&generation).expect("newly visible job");
        assert_eq!(second.key, (2, 0));
        queue.finish_in_flight();

        // Generation bump causes stale pending jobs to be skipped without decoding.
        generation.store(2, Ordering::Release);
        worklist.replace(vec![job(1, 1), job(2, 99)]);
        let third = queue.pop(&generation).expect("current-generation job");
        assert_eq!(third.key, (99, 0));
        queue.finish_in_flight();

        // Dropping worklist closes the queue so pop returns None.
        drop(worklist);
        assert_eq!(queue.pop(&generation), None);
    }

    #[test]
    fn visible_pending_jobs_allows_requeue_after_scroll_away_and_back() {
        let backend = Arc::new(FakeImageBackend::new());
        let mut store = ImageStore::new(backend);
        let make_msg = |id: i64, name: &str| {
            let mut m = message(id, "");
            let mut att = photo(name);
            att.preview = PreviewState::Ready(PathBuf::from(format!("/tmp/{name}")));
            m.attachments.push(att);
            m
        };
        let conv = conversation(1, vec![make_msg(10, "a.jpg"), make_msg(20, "b.jpg")]);
        assert_eq!(store.sync_conversation(Some(&conv)), []);

        store.set_visible([(20, 0)]);
        let first: Vec<_> = store
            .visible_pending_jobs()
            .into_iter()
            .map(|j| j.key)
            .collect();
        assert_eq!(first, [(20, 0)]);

        // Scroll away before (20, 0) was decoded, then scroll back: (20, 0) is still offered.
        store.set_visible([(10, 0)]);
        assert_eq!(
            store
                .visible_pending_jobs()
                .into_iter()
                .map(|j| j.key)
                .collect::<Vec<_>>(),
            [(10, 0)]
        );
        store.set_visible([(20, 0)]);
        assert_eq!(
            store
                .visible_pending_jobs()
                .into_iter()
                .map(|j| j.key)
                .collect::<Vec<_>>(),
            [(20, 0)]
        );
    }
}
