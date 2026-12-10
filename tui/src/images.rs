//! Terminal image backend seam, cell sizing, and per-conversation decoded image store.

use std::collections::HashMap;
use std::collections::hash_map::RandomState;
use std::fmt::{self, Write as _};
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

use image::{DynamicImage, ImageFormat, ImageReader};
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

/// Reads the pixel dimensions of a JPEG file from its header without decoding the full image.
///
/// # Errors
/// Returns an error if `path` cannot be opened or does not contain a valid JPEG header.
pub fn read_jpeg_dimensions(path: &Path) -> io::Result<(u32, u32)> {
    let file = File::open(path)?;
    let reader = BufReader::new(file);
    ImageReader::with_format(reader, ImageFormat::Jpeg)
        .into_dimensions()
        .map_err(image_error_to_io)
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
    ImageReader::with_format(reader, ImageFormat::Jpeg)
        .decode()
        .map_err(image_error_to_io)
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
    pending_jobs: Vec<DecodeJob>,
    pending_deletes: Vec<u32>,
}

impl fmt::Debug for ImageStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ImageStore")
            .field("chat_id", &self.chat_id)
            .field("max_cols", &self.max_cols)
            .field("generation", &self.current_generation())
            .field("entries", &self.entries.len())
            .field("pending_jobs", &self.pending_jobs.len())
            .field("pending_deletes", &self.pending_deletes.len())
            .finish_non_exhaustive()
    }
}

impl ImageStore {
    #[must_use]
    pub fn new(backend: Arc<dyn ImageBackend>) -> Self {
        Self {
            backend,
            chat_id: None,
            max_cols: MAX_IMAGE_COLS,
            generation: Arc::new(AtomicU64::new(0)),
            entries: HashMap::new(),
            pending_jobs: Vec::new(),
            pending_deletes: Vec::new(),
        }
    }

    #[must_use]
    pub fn generation_counter(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.generation)
    }

    fn current_generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    fn bump_generation(&mut self) -> u64 {
        let next = self.current_generation().wrapping_add(1);
        self.generation.store(next, Ordering::Release);
        next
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
        let mut stale_pending = false;
        let mut stale_keys = Vec::new();
        self.entries.retain(|key, entry| {
            let keep = active
                .get(key)
                .is_some_and(|path| *path == entry.path.as_path());
            if !keep {
                if matches!(entry.state, EntryState::Pending { .. }) {
                    stale_pending = true;
                }
                if let EntryState::Ready { image, .. } = &entry.state
                    && let Some(id) = image.kitty_id()
                {
                    self.pending_deletes.push(id);
                }
                stale_keys.push(*key);
            }
            keep
        });
        if stale_pending {
            let generation = self.bump_generation();
            self.pending_jobs.clear();
            self.queue_pending_jobs(generation);
        } else if !stale_keys.is_empty() {
            self.pending_jobs
                .retain(|job| !stale_keys.contains(&job.key));
        }
    }

    fn register_ready_photo(&mut self, key: PhotoKey, path: &Path) -> Option<String> {
        let font = self.backend.font_size();
        let generation = self.current_generation();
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
                if size.width > 0 && size.height > 0 {
                    self.pending_jobs.push(DecodeJob {
                        generation,
                        key,
                        path: path.to_path_buf(),
                        target: size,
                    });
                }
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
        let generation = self.bump_generation();
        self.pending_jobs.clear();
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
        self.queue_pending_jobs(generation);
    }

    pub fn retransmit(&mut self) {
        let generation = self.bump_generation();
        self.pending_jobs.clear();
        for entry in self.entries.values_mut() {
            if let EntryState::Ready { dims, size, image } = &entry.state {
                if let Some(id) = image.kitty_id() {
                    self.pending_deletes.push(id);
                }
                entry.state = EntryState::Pending {
                    dims: *dims,
                    size: *size,
                };
            }
        }
        self.queue_pending_jobs(generation);
    }

    pub fn on_decoded(&mut self, result: DecodeResult) -> Option<(PhotoKey, String)> {
        if result.generation != self.current_generation() {
            return None;
        }
        let entry = self.entries.get_mut(&result.key)?;
        let EntryState::Pending { dims, .. } = entry.state else {
            return None;
        };
        match result.result {
            Ok(image) => {
                let size = image.size();
                entry.state = EntryState::Ready { dims, size, image };
                None
            }
            Err(err) => {
                entry.state = EntryState::Failed;
                Some((result.key, err.to_string()))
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
        if let Some(EntryState::Ready { image, .. }) =
            self.entries.get_mut(&key).map(|entry| &mut entry.state)
        {
            image.render(area, pos, buf);
        }
    }

    pub fn take_jobs(&mut self) -> Vec<DecodeJob> {
        std::mem::take(&mut self.pending_jobs)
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
        self.pending_jobs.clear();
        for entry in self.entries.values() {
            if let EntryState::Ready { image, .. } = &entry.state
                && let Some(id) = image.kitty_id()
            {
                self.pending_deletes.push(id);
            }
        }
        self.entries.clear();
        self.chat_id = None;
    }

    fn queue_pending_jobs(&mut self, generation: u64) {
        let mut jobs: Vec<DecodeJob> = self
            .entries
            .iter()
            .filter_map(|(&key, entry)| match entry.state {
                EntryState::Pending { size, .. } if size.width > 0 && size.height > 0 => {
                    Some(DecodeJob {
                        generation,
                        key,
                        path: entry.path.clone(),
                        target: size,
                    })
                }
                EntryState::Pending { .. } | EntryState::Ready { .. } | EntryState::Failed => None,
            })
            .collect();
        jobs.sort_by_key(|job| job.key);
        self.pending_jobs.extend(jobs);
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
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: job.generation,
                key: job.key,
                result: Ok(prepared),
            }),
            None
        );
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

        let jobs = store.take_jobs();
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

        let jobs2 = store.take_jobs();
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
            None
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
        let jobs3 = store.take_jobs();
        decode_job(&mut store, &backend, &jobs3[0]);
        store.render(key, area, (0, 0), &mut buf);
        store.ensure_max_cols(10);
        store.ensure_max_cols(10);
        assert!(
            store
                .take_delete_escape()
                .is_some_and(|e| e.contains("a=d,d=I,i="))
        );
        let jobs4 = store.take_jobs();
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
        let jobs5 = store.take_jobs();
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

        let jobs = store.take_jobs();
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
            matches!(failed, Some(((20, 1), ref reason)) if reason.contains("corrupt scan data"))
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
        assert_eq!(store.take_jobs(), []);

        store.ensure_max_cols(36);
        let jobs = store.take_jobs();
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

        let jobs = store.take_jobs();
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
        assert_eq!(store.on_decoded(result), None);

        // Duplicate decode result for an already-Ready entry is ignored.
        let dup = backend.prepare(&jobs[0].path, jobs[0].target).unwrap();
        assert_eq!(
            store.on_decoded(DecodeResult {
                generation: jobs[0].generation,
                key: jobs[0].key,
                result: Ok(dup),
            }),
            None
        );

        // Render and resize with both Ready and Failed entries present.
        let area = Rect::new(0, 0, 40, 10);
        let mut buf = Buffer::empty(area);
        store.render((1, 1), area, (0, 0), &mut buf);
        store.ensure_max_cols(12);
        assert!(store.take_delete_escape().is_some());
        let resized_jobs = store.take_jobs();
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
        assert_eq!(store.take_jobs(), []);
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
        for job in store.take_jobs() {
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
}
