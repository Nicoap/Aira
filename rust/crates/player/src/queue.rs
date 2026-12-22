//! Pure-std playback queue model for the Rust desktop player.
//!
//! This is a port of the queue semantics used by the legacy Kotlin/JVM player
//! (`JvmMediaPlayerHandlerImpl` + `VlcPlayerAdapter`, with the Android
//! `BetterShuffleOrder`/Media3 timeline behaviour where it is clearer):
//!
//! * The **source list** (`items`) keeps the user-visible / original insertion order.
//! * Every item gets a private stable [`EntryId`], so duplicate tracks (same
//!   media id) are distinct queue entries and all mutations stay index-safe.
//! * A separate **shuffle order** is kept as a permutation of entry ids. Enabling
//!   shuffle keeps the current track first, exactly like
//!   `VlcPlayerAdapter.createShuffleOrder()`.
//! * Repeat modes are `Off -> All -> One -> Off` (`PlayerEvent.Repeat`).
//! * Navigation follows VLC's `getNextMediaItemIndex` / `getPreviousMediaItemIndex`
//!   semantics (repeat one stays on the same entry, repeat all wraps, shuffle
//!   walks the shuffle order, shuffle-off stops at the queue end), plus a played
//!   **history** stack so `previous()` can return to the track that actually
//!   played before (removed entries are purged from history).
//! * [`QueueSnapshot`] is a plain-data, serialization-friendly state that the
//!   host can map to `core::models::PlaybackQueueState` / SQLite persistence and
//!   restore later.
//!
//! The module has no dependencies outside `std`, so it can be compiled and
//! tested on its own (`rustc --test queue.rs`) before `lib.rs` declares it.

use std::collections::{HashMap, HashSet};
use std::fmt;
use std::time::{SystemTime, UNIX_EPOCH};

/// Stable identifier of one entry inside a [`PlaybackQueue`].
///
/// It is unique per queue entry (not per media id): two copies of the same
/// track have different entry ids, which is what makes duplicate-safe removal,
/// reordering and restoration possible.
pub type EntryId = u64;

/// Maximum number of entries retained in the played history.
pub const MAX_HISTORY: usize = 1000;

/// Repeat mode of the queue.
///
/// The legacy app stores `"REPEAT_MODE_OFF"`, `"REPEAT_MODE_ONE"` and
/// `"REPEAT_MODE_ALL"`; [`RepeatMode::parse`] accepts those as well as the
/// short forms used by the Rust gap-audit model (`"off"`, `"all"`, `"one"`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RepeatMode {
    /// Stop at the end of the queue (no wrap).
    #[default]
    Off,
    /// Wrap around to the beginning / end of the queue.
    All,
    /// Repeat the current entry.
    One,
}

impl RepeatMode {
    /// Cycles `Off -> All -> One -> Off`, matching `PlayerEvent.Repeat`.
    #[must_use]
    pub fn cycle(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    /// Short lowercase identifier for persistence (`"off"`, `"all"`, `"one"`).
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::All => "all",
            Self::One => "one",
        }
    }

    /// Parses either the short form or the legacy DataStore constant
    /// (`REPEAT_MODE_OFF` / `REPEAT_MODE_ALL` / `REPEAT_MODE_ONE`) and
    /// `RepeatState.None` (`"none"`).
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_uppercase().as_str() {
            "OFF" | "NONE" | "REPEAT_MODE_OFF" => Some(Self::Off),
            "ALL" | "REPEAT_MODE_ALL" => Some(Self::All),
            "ONE" | "REPEAT_MODE_ONE" => Some(Self::One),
            _ => None,
        }
    }
}

impl fmt::Display for RepeatMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Identity needed for duplicate detection / removal.
///
/// In the host this should be implemented for `core::models::Track` by
/// returning `&self.video_id` (or whatever media identity is authoritative).
pub trait QueueItem {
    /// Media identity of the item. Entries with the same id are duplicates.
    fn queue_item_id(&self) -> &str;
}

/// Errors returned by queue mutation and restore operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueueError {
    /// An index was outside the valid range for the current queue.
    IndexOutOfBounds { index: usize, len: usize },
    /// A serialized/snapshot state failed validation.
    InvalidSnapshot(&'static str),
}

impl fmt::Display for QueueError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::IndexOutOfBounds { index, len } => {
                write!(f, "queue index {index} out of bounds (len {len})")
            }
            Self::InvalidSnapshot(reason) => write!(f, "invalid queue snapshot: {reason}"),
        }
    }
}

impl std::error::Error for QueueError {}

/// One past entry recorded in playback history.
///
/// The item is cloned when it is pushed so history stays usable even if the
/// queue itself is later edited (removed entries are purged from history).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry<T> {
    pub entry_id: EntryId,
    pub item: T,
}

/// Plain-data snapshot of the queue, suitable for persistence.
///
/// Indices refer to the snapshot's own `items` vector. The host can convert
/// this to/from `core::models::PlaybackQueueState` or a Room/JSON row without
/// depending on the queue's internal entry ids.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QueueSnapshot<T> {
    /// Items in source (original / unshuffled) order.
    pub items: Vec<T>,
    /// Current entry as an index into `items`, or `None` if nothing is selected.
    pub current_index: Option<usize>,
    /// Whether shuffle playback order is active.
    pub shuffle_enabled: bool,
    /// Shuffle order as indices into `items`. Must be a permutation of
    /// `0..items.len()` when `shuffle_enabled` is true; ignored otherwise.
    pub shuffle_order: Vec<usize>,
    /// Repeat mode.
    pub repeat_mode: RepeatMode,
    /// Played history as chronological indices into `items` (oldest first).
    pub history_indices: Vec<usize>,
}

/// A robust, duplicate-safe playback queue with shuffle, repeat and history.
///
/// See the module-level documentation for the model. All mutating methods are
/// panic-free for arbitrary indices; invalid indices either return `None` /
/// `Err` or are explicitly documented as no-ops.
#[derive(Clone, Debug)]
pub struct PlaybackQueue<T> {
    /// Source order items.
    items: Vec<T>,
    /// Parallel to `items`: unique stable entry id for each source position.
    entry_ids: Vec<EntryId>,
    /// Currently active entry id.
    current_id: Option<EntryId>,
    /// Whether playback follows `shuffle_order` instead of source order.
    shuffle_enabled: bool,
    /// Permutation of all entry ids when shuffle is enabled; empty otherwise.
    shuffle_order: Vec<EntryId>,
    /// Repeat behaviour.
    repeat_mode: RepeatMode,
    /// Previously played/selected entries, most recent last.
    history: Vec<HistoryEntry<T>>,
    /// Monotonic id allocator.
    next_entry_id: EntryId,
}

impl<T> Default for PlaybackQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T> PlaybackQueue<T> {
    /// Creates an empty queue with shuffle off and repeat off.
    #[must_use]
    pub fn new() -> Self {
        Self {
            items: Vec::new(),
            entry_ids: Vec::new(),
            current_id: None,
            shuffle_enabled: false,
            shuffle_order: Vec::new(),
            repeat_mode: RepeatMode::Off,
            history: Vec::new(),
            next_entry_id: 1,
        }
    }

    /// Creates a queue from `items`, selecting the first item when non-empty.
    #[must_use]
    pub fn with_items(items: impl IntoIterator<Item = T>) -> Self {
        let mut queue = Self::new();
        queue.load(items, Some(0));
        queue
    }

    /// Creates a queue from `items` and selects `start_index` if it is valid.
    ///
    /// An out-of-range start index results in no current selection (it is not
    /// silently clamped) so callers can detect stale persisted indices.
    #[must_use]
    pub fn from_items(items: impl IntoIterator<Item = T>, start_index: Option<usize>) -> Self {
        let mut queue = Self::new();
        queue.load(items, start_index);
        queue
    }

    /// Replaces the whole queue with `items` and selects `start_index` if valid.
    ///
    /// Entry ids are reassigned from `1..=len`, history is cleared, and the
    /// current shuffle/repeat modes are preserved. When shuffle is enabled a
    /// fresh shuffle order is built with the selected item first (matching VLC).
    /// Returns the newly selected item, if any.
    pub fn load(
        &mut self,
        items: impl IntoIterator<Item = T>,
        start_index: Option<usize>,
    ) -> Option<&T> {
        self.items = items.into_iter().collect();
        let len = self.items.len();
        self.entry_ids = (1..=len as EntryId).collect();
        self.next_entry_id = len as EntryId + 1;
        self.current_id = start_index
            .filter(|&index| index < len)
            .map(|index| index as EntryId + 1);
        self.history.clear();
        if self.shuffle_enabled {
            self.rebuild_shuffle_order(None);
        } else {
            self.shuffle_order.clear();
        }
        self.current()
    }

    /// Number of entries in the queue.
    #[must_use]
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// True when the queue contains no entries.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Source-order items (original insertion order, updated by `move_item`).
    #[must_use]
    pub fn items(&self) -> &[T] {
        &self.items
    }

    /// Parallel entry ids for [`Self::items`].
    #[must_use]
    pub fn entry_ids(&self) -> &[EntryId] {
        &self.entry_ids
    }

    /// Entry id at a source index.
    #[must_use]
    pub fn entry_id_at(&self, index: usize) -> Option<EntryId> {
        self.entry_ids.get(index).copied()
    }

    /// Item at a source index.
    #[must_use]
    pub fn item_at(&self, index: usize) -> Option<&T> {
        self.items.get(index)
    }

    /// Looks up an item by its stable entry id.
    #[must_use]
    pub fn item_by_id(&self, entry_id: EntryId) -> Option<&T> {
        let index = self.index_of_id(entry_id)?;
        self.items.get(index)
    }

    /// Current entry id.
    #[must_use]
    pub fn current_entry_id(&self) -> Option<EntryId> {
        self.current_id
    }

    /// Current entry's source index, or `None` when nothing is selected.
    #[must_use]
    pub fn current_index(&self) -> Option<usize> {
        self.current_id.and_then(|id| self.index_of_id(id))
    }

    /// Currently selected item.
    #[must_use]
    pub fn current(&self) -> Option<&T> {
        self.current_index().and_then(|index| self.items.get(index))
    }

    /// Whether shuffle playback order is enabled.
    #[must_use]
    pub fn is_shuffle_enabled(&self) -> bool {
        self.shuffle_enabled
    }

    /// Current repeat mode.
    #[must_use]
    pub fn repeat_mode(&self) -> RepeatMode {
        self.repeat_mode
    }

    /// Sets the repeat mode.
    pub fn set_repeat_mode(&mut self, mode: RepeatMode) {
        self.repeat_mode = mode;
    }

    /// Cycles repeat mode `Off -> All -> One -> Off` and returns the new mode.
    pub fn cycle_repeat_mode(&mut self) -> RepeatMode {
        self.repeat_mode = self.repeat_mode.cycle();
        self.repeat_mode
    }

    /// Shuffle order as entry ids (empty while shuffle is disabled).
    #[must_use]
    pub fn shuffle_order(&self) -> &[EntryId] {
        &self.shuffle_order
    }

    /// Playback order as source indices.
    ///
    /// When shuffle is disabled this is simply `0..len`. When enabled it is the
    /// shuffle permutation expressed as indices into [`Self::items`].
    #[must_use]
    pub fn playback_order_indices(&self) -> Vec<usize> {
        if self.shuffle_enabled {
            self.shuffle_order
                .iter()
                .filter_map(|&id| self.index_of_id(id))
                .collect()
        } else {
            (0..self.items.len()).collect()
        }
    }

    /// Playback order as item references.
    #[must_use]
    pub fn playback_items(&self) -> Vec<&T> {
        self.playback_order_indices()
            .into_iter()
            .filter_map(|index| self.items.get(index))
            .collect()
    }

    /// Played history entries, oldest first.
    #[must_use]
    pub fn history_entries(&self) -> &[HistoryEntry<T>] {
        &self.history
    }

    /// Number of entries in played history.
    #[must_use]
    pub fn history_len(&self) -> usize {
        self.history.len()
    }

    /// Items in played history, oldest first.
    pub fn history_items(&self) -> impl Iterator<Item = &T> {
        self.history.iter().map(|entry| &entry.item)
    }

    /// Clears played history without touching the queue.
    pub fn clear_history(&mut self) {
        self.history.clear();
    }

    fn index_of_id(&self, entry_id: EntryId) -> Option<usize> {
        self.entry_ids.iter().position(|&id| id == entry_id)
    }

    fn alloc_id(&mut self) -> EntryId {
        let id = self.next_entry_id;
        self.next_entry_id = self.next_entry_id.saturating_add(1);
        id
    }

    fn push_history(&mut self, entry_id: EntryId, item: T) {
        if self.history.last().map(|entry| entry.entry_id) == Some(entry_id) {
            return;
        }
        if self.history.len() >= MAX_HISTORY {
            let overflow = self.history.len() + 1 - MAX_HISTORY;
            self.history.drain(..overflow);
        }
        self.history.push(HistoryEntry { entry_id, item });
    }

    fn playback_order_ids(&self) -> Vec<EntryId> {
        if self.shuffle_enabled {
            self.shuffle_order.clone()
        } else {
            self.entry_ids.clone()
        }
    }

    fn random_seed(&self) -> u64 {
        let time_seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15);
        let address_seed = (self as *const Self as usize) as u64;
        time_seed ^ address_seed.rotate_left(17) ^ self.next_entry_id
    }

    fn rebuild_shuffle_order(&mut self, seed: Option<u64>) {
        let mut ids = self.entry_ids.clone();
        if let Some(current_id) = self.current_id {
            if let Some(position) = ids.iter().position(|&id| id == current_id) {
                ids.remove(position);
            }
        }
        let mut state = seed.unwrap_or_else(|| self.random_seed());
        // Fisher-Yates over all remaining entries, then current goes first.
        if ids.len() > 1 {
            for i in (1..ids.len()).rev() {
                let j = (splitmix64(&mut state) % (i as u64 + 1)) as usize;
                ids.swap(i, j);
            }
        }
        if let Some(current_id) = self.current_id {
            ids.insert(0, current_id);
        }
        self.shuffle_order = ids;
    }

    /// Enables or disables shuffle playback.
    ///
    /// Enabling builds a fresh shuffle order keeping the current entry first
    /// (old `createShuffleOrder` behaviour); disabling clears the shuffle order
    /// and returns to source order without changing the current entry.
    pub fn set_shuffle_enabled(&mut self, enabled: bool) {
        if enabled == self.shuffle_enabled {
            return;
        }
        self.shuffle_enabled = enabled;
        if enabled {
            self.rebuild_shuffle_order(None);
        } else {
            self.shuffle_order.clear();
        }
    }

    /// Same as [`Self::set_shuffle_enabled`] with a caller-provided RNG seed
    /// for deterministic ordering (useful for tests and reproducible state).
    pub fn set_shuffle_enabled_with_seed(&mut self, enabled: bool, seed: u64) {
        self.shuffle_enabled = enabled;
        if enabled {
            self.rebuild_shuffle_order(Some(seed));
        } else {
            self.shuffle_order.clear();
        }
    }

    /// Rebuilds the shuffle order with a random seed, keeping current first.
    ///
    /// Does nothing while shuffle is disabled.
    pub fn reshuffle(&mut self) {
        if !self.shuffle_enabled {
            return;
        }
        let seed = self.random_seed();
        self.rebuild_shuffle_order(Some(seed));
    }

    /// Rebuilds the shuffle order with a deterministic seed, keeping current first.
    ///
    /// Does nothing while shuffle is disabled.
    pub fn reshuffle_with_seed(&mut self, seed: u64) {
        if !self.shuffle_enabled {
            return;
        }
        self.rebuild_shuffle_order(Some(seed));
    }

    /// Appends an item to the end of the queue and returns its entry id.
    ///
    /// In shuffle mode the new entry is also appended to the end of the shuffle
    /// order (it plays after the current shuffled cycle, before repeat-all wrap).
    /// If nothing was selected yet, the new entry becomes the current entry
    /// (matches the legacy player auto-starting the first added item).
    pub fn add_to_queue(&mut self, item: T) -> EntryId {
        let id = self.alloc_id();
        self.items.push(item);
        self.entry_ids.push(id);
        if self.shuffle_enabled {
            self.shuffle_order.push(id);
        }
        if self.current_id.is_none() {
            self.current_id = Some(id);
        }
        id
    }

    /// Appends many items in order and returns their entry ids.
    pub fn add_many(&mut self, items: impl IntoIterator<Item = T>) -> Vec<EntryId> {
        items
            .into_iter()
            .map(|item| self.add_to_queue(item))
            .collect()
    }

    /// Inserts an item ("Play next") immediately after the current entry.
    ///
    /// * Source order: inserted at `current_index + 1`.
    /// * Shuffle order: inserted immediately after the current entry's position
    ///   in the shuffle order (old `insertIntoShuffleOrder` with
    ///   `afterShufflePos`), so it is the next track played.
    /// * If the queue is empty or has no current selection, the item is inserted
    ///   at the front and becomes current.
    pub fn play_next(&mut self, item: T) -> EntryId {
        let Some(current_id) = self.current_id else {
            let id = self.alloc_id();
            self.items.insert(0, item);
            self.entry_ids.insert(0, id);
            if self.shuffle_enabled {
                self.shuffle_order.insert(0, id);
            }
            self.current_id = Some(id);
            return id;
        };

        let source_index = self
            .index_of_id(current_id)
            .map(|index| index + 1)
            .unwrap_or(self.items.len());
        let shuffle_pos = if self.shuffle_enabled {
            self.shuffle_order.iter().position(|&id| id == current_id)
        } else {
            None
        };

        let id = self.alloc_id();
        self.items.insert(source_index, item);
        self.entry_ids.insert(source_index, id);
        if self.shuffle_enabled {
            match shuffle_pos {
                Some(position) => self.shuffle_order.insert(position + 1, id),
                None => self.shuffle_order.push(id),
            }
        }
        id
    }

    /// Inserts an item at a source index (`index <= len`).
    ///
    /// In shuffle mode the entry is placed in the shuffle order before whatever
    /// entry occupied that source position (or appended when inserting at the
    /// end). If nothing was selected, the inserted item becomes current.
    pub fn insert_at(&mut self, index: usize, item: T) -> Result<EntryId, QueueError> {
        if index > self.items.len() {
            return Err(QueueError::IndexOutOfBounds {
                index,
                len: self.items.len(),
            });
        }
        let shuffle_before = if self.shuffle_enabled {
            self.entry_ids
                .get(index)
                .and_then(|&id| self.shuffle_order.iter().position(|&x| x == id))
        } else {
            None
        };
        let id = self.alloc_id();
        self.items.insert(index, item);
        self.entry_ids.insert(index, id);
        if self.shuffle_enabled {
            match shuffle_before {
                Some(position) => self.shuffle_order.insert(position, id),
                None => self.shuffle_order.push(id),
            }
        }
        if self.current_id.is_none() {
            self.current_id = Some(id);
        }
        Ok(id)
    }

    /// Selects a source index, pushing the previously selected entry into
    /// history (unless it is the same entry). Returns the selected item.
    pub fn select_index(&mut self, index: usize) -> Option<&T>
    where
        T: Clone,
    {
        let id = *self.entry_ids.get(index)?;
        self.select_by_id(id, true)
    }

    /// Selects an entry by stable entry id, pushing the previously selected
    /// entry into history. Returns `None` for unknown ids.
    pub fn select_entry_id(&mut self, entry_id: EntryId) -> Option<&T>
    where
        T: Clone,
    {
        if self.index_of_id(entry_id).is_none() {
            return None;
        }
        self.select_by_id(entry_id, true)
    }

    fn select_by_id(&mut self, entry_id: EntryId, push_history: bool) -> Option<&T>
    where
        T: Clone,
    {
        let index = self.index_of_id(entry_id)?;
        if self.current_id == Some(entry_id) {
            return self.items.get(index);
        }
        if push_history {
            if let Some(old_id) = self.current_id {
                if let Some(old_index) = self.index_of_id(old_id) {
                    let old_item = self.items.get(old_index)?.clone();
                    self.push_history(old_id, old_item);
                }
            }
        }
        self.current_id = Some(entry_id);
        self.items.get(index)
    }

    /// Source index that [`Self::next`] would select, without mutating state.
    ///
    /// Respects repeat one (returns current), shuffle order, repeat all wrap and
    /// returns `None` at the end of a non-repeating queue.
    #[must_use]
    pub fn peek_next(&self) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        let Some(current_id) = self.current_id else {
            let order = self.playback_order_ids();
            return order.first().and_then(|&id| self.index_of_id(id));
        };
        if self.repeat_mode == RepeatMode::One {
            return self.current_index();
        }
        let order = self.playback_order_ids();
        let position = order.iter().position(|&id| id == current_id)?;
        if position + 1 < order.len() {
            self.index_of_id(order[position + 1])
        } else if self.repeat_mode == RepeatMode::All {
            order.first().and_then(|&id| self.index_of_id(id))
        } else {
            None
        }
    }

    /// Source index that [`Self::previous`] would select, without mutating state.
    ///
    /// Repeat one keeps the current entry. Otherwise the most recent valid
    /// history entry wins; if history is empty it falls back to the previous
    /// entry in playback order (wrapping only with repeat all).
    #[must_use]
    pub fn peek_previous(&self) -> Option<usize> {
        if self.items.is_empty() {
            return None;
        }
        if self.repeat_mode == RepeatMode::One {
            return self.current_index();
        }
        if let Some(current_id) = self.current_id {
            for entry in self.history.iter().rev() {
                if let Some(index) = self.index_of_id(entry.entry_id) {
                    return Some(index);
                }
            }
            let order = self.playback_order_ids();
            let position = order.iter().position(|&id| id == current_id)?;
            if position > 0 {
                self.index_of_id(order[position - 1])
            } else if self.repeat_mode == RepeatMode::All {
                order.last().and_then(|&id| self.index_of_id(id))
            } else {
                None
            }
        } else {
            None
        }
    }

    /// Whether [`Self::next`] can select a different/again-playable entry.
    #[must_use]
    pub fn has_next(&self) -> bool {
        self.peek_next().is_some()
    }

    /// Whether [`Self::previous`] can select an entry.
    #[must_use]
    pub fn has_previous(&self) -> bool {
        self.peek_previous().is_some()
    }

    /// Advances to the next entry according to shuffle/repeat rules.
    ///
    /// * Empty queue: `None`.
    /// * No current selection: selects the first entry of the playback order.
    /// * `RepeatMode::One`: returns the current entry again (no history entry).
    /// * End of queue with `RepeatMode::Off`: returns `None` and leaves state
    ///   untouched (current entry and history unchanged).
    /// * Otherwise selects the next entry, pushing the old current entry into
    ///   history.
    pub fn next(&mut self) -> Option<&T>
    where
        T: Clone,
    {
        if self.items.is_empty() {
            return None;
        }
        let Some(current_id) = self.current_id else {
            let order = self.playback_order_ids();
            let first_id = *order.first()?;
            return self.select_by_id(first_id, false);
        };
        if self.repeat_mode == RepeatMode::One {
            return self.current();
        }
        let order = self.playback_order_ids();
        let position = order.iter().position(|&id| id == current_id)?;
        let target_id = if position + 1 < order.len() {
            Some(order[position + 1])
        } else if self.repeat_mode == RepeatMode::All {
            order.first().copied()
        } else {
            None
        };
        match target_id {
            Some(id) => self.select_by_id(id, true),
            None => None,
        }
    }

    /// Selects the previous entry.
    ///
    /// * Empty queue or no current selection: `None`.
    /// * `RepeatMode::One`: returns the current entry again (no history change).
    /// * Otherwise pops the most recent valid history entry, if any, and makes
    ///   it current without pushing the entry we left (so repeated `previous`
    ///   walks further back instead of toggling).
    /// * With empty history, falls back to the previous entry in playback order
    ///   (wraps to the last entry only with `RepeatMode::All`; returns `None` at
    ///   the start of a non-repeating queue).
    pub fn previous(&mut self) -> Option<&T>
    where
        T: Clone,
    {
        if self.items.is_empty() {
            return None;
        }
        if self.repeat_mode == RepeatMode::One {
            return self.current();
        }
        let Some(current_id) = self.current_id else {
            return None;
        };

        while let Some(entry) = self.history.pop() {
            if let Some(index) = self.index_of_id(entry.entry_id) {
                self.current_id = Some(entry.entry_id);
                return self.items.get(index);
            }
        }

        let order = self.playback_order_ids();
        let position = order.iter().position(|&id| id == current_id)?;
        let target_id = if position > 0 {
            Some(order[position - 1])
        } else if self.repeat_mode == RepeatMode::All {
            order.last().copied()
        } else {
            None
        };
        let target_id = target_id?;
        let index = self.index_of_id(target_id)?;
        self.current_id = Some(target_id);
        self.items.get(index)
    }

    /// Moves an item within the **source** list (`from` and `to` are final
    /// source indices, `to < len`). Current selection, history and shuffle
    /// order are preserved by entry id; in shuffle mode this changes where the
    /// item sits in the unshuffled list but not the shuffle playback order.
    pub fn move_item(&mut self, from: usize, to: usize) -> Result<(), QueueError> {
        let len = self.items.len();
        if from >= len {
            return Err(QueueError::IndexOutOfBounds { index: from, len });
        }
        if to >= len {
            return Err(QueueError::IndexOutOfBounds { index: to, len });
        }
        if from == to {
            return Ok(());
        }
        let item = self.items.remove(from);
        let id = self.entry_ids.remove(from);
        self.items.insert(to, item);
        self.entry_ids.insert(to, id);
        Ok(())
    }

    /// Moves an item within the **playback order** (`from` and `to` are
    /// positions in [`Self::playback_order_indices`]).
    ///
    /// With shuffle disabled this is equivalent to [`Self::move_item`]. With
    /// shuffle enabled it reorders the shuffle order, leaving source order
    /// untouched. Current selection and history are preserved by entry id.
    pub fn move_in_playback_order(&mut self, from: usize, to: usize) -> Result<(), QueueError> {
        if !self.shuffle_enabled {
            return self.move_item(from, to);
        }
        let len = self.shuffle_order.len();
        if from >= len {
            return Err(QueueError::IndexOutOfBounds { index: from, len });
        }
        if to >= len {
            return Err(QueueError::IndexOutOfBounds { index: to, len });
        }
        if from == to {
            return Ok(());
        }
        let id = self.shuffle_order.remove(from);
        self.shuffle_order.insert(to, id);
        Ok(())
    }

    /// Swaps two entries in source order (old `swap(from, to)` UI action).
    ///
    /// In shuffle mode the shuffle order is left untouched, so playback order
    /// does not change; use [`Self::move_in_playback_order`] for that.
    pub fn swap(&mut self, a: usize, b: usize) -> Result<(), QueueError> {
        let len = self.items.len();
        if a >= len {
            return Err(QueueError::IndexOutOfBounds { index: a, len });
        }
        if b >= len {
            return Err(QueueError::IndexOutOfBounds { index: b, len });
        }
        if a != b {
            self.items.swap(a, b);
            self.entry_ids.swap(a, b);
        }
        Ok(())
    }

    /// Removes and returns the item at a source index.
    ///
    /// If the removed entry was current, selection moves to the next entry in
    /// playback order, or — when there is no next — wraps to the first entry for
    /// `RepeatMode::All` or falls back to the previous entry. If the queue
    /// becomes empty, current becomes `None`. History entries for the removed
    /// entry are dropped; shuffle order is kept a valid permutation.
    pub fn remove(&mut self, index: usize) -> Option<T> {
        if index >= self.items.len() {
            return None;
        }
        let removed_id = self.entry_ids[index];
        let was_current = self.current_id == Some(removed_id);
        let replacement_id = if was_current {
            self.replacement_after_removing_current(removed_id)
        } else {
            None
        };

        let item = self.items.remove(index);
        self.entry_ids.remove(index);
        if self.shuffle_enabled {
            self.shuffle_order.retain(|&id| id != removed_id);
        }
        self.history.retain(|entry| entry.entry_id != removed_id);
        if was_current {
            self.current_id = replacement_id;
        }
        Some(item)
    }

    fn replacement_after_removing_current(&self, current_id: EntryId) -> Option<EntryId> {
        if self.items.len() <= 1 {
            return None;
        }
        let order = self.playback_order_ids();
        let position = order.iter().position(|&id| id == current_id)?;
        if position + 1 < order.len() {
            return Some(order[position + 1]);
        }
        if self.repeat_mode == RepeatMode::All {
            return order.first().copied();
        }
        if position > 0 {
            return Some(order[position - 1]);
        }
        None
    }

    /// Removes an entry by stable entry id. Returns `None` if it is not present.
    pub fn remove_by_id(&mut self, entry_id: EntryId) -> Option<T> {
        let index = self.index_of_id(entry_id)?;
        self.remove(index)
    }

    /// Indices of duplicate entries (by [`QueueItem::queue_item_id`]), keeping
    /// the first occurrence. Matches the queue-sheet `duplicateIndices` helper.
    #[must_use]
    pub fn duplicate_indices(&self) -> Vec<usize>
    where
        T: QueueItem,
    {
        let mut seen = HashSet::new();
        self.items
            .iter()
            .enumerate()
            .filter_map(|(index, item)| {
                if seen.insert(item.queue_item_id().to_owned()) {
                    None
                } else {
                    Some(index)
                }
            })
            .collect()
    }

    /// Removes later duplicates by [`QueueItem::queue_item_id`], keeping the
    /// first occurrence of every identity. Returns the number removed.
    ///
    /// If the current entry was a duplicate that got removed, selection moves to
    /// the kept first occurrence of the same media id. Shuffle order and history
    /// are purged of removed entry ids.
    pub fn remove_duplicates(&mut self) -> usize
    where
        T: QueueItem,
    {
        let mut first_id_by_media: HashMap<String, EntryId> = HashMap::new();
        let mut kept_ids: HashSet<EntryId> = HashSet::new();
        let mut removed_current_replacement: Option<EntryId> = None;
        let mut removed_count = 0usize;

        for (index, item) in self.items.iter().enumerate() {
            let id = self.entry_ids[index];
            let media_id = item.queue_item_id().to_owned();
            if let Some(&first_id) = first_id_by_media.get(&media_id) {
                removed_count += 1;
                if self.current_id == Some(id) {
                    removed_current_replacement = Some(first_id);
                }
            } else {
                first_id_by_media.insert(media_id, id);
                kept_ids.insert(id);
            }
        }

        if removed_count == 0 {
            return 0;
        }

        let mut kept_items = Vec::with_capacity(self.items.len() - removed_count);
        let mut kept_entry_ids = Vec::with_capacity(self.items.len() - removed_count);
        for (index, item) in self.items.drain(..).enumerate() {
            let id = self.entry_ids[index];
            if kept_ids.contains(&id) {
                kept_items.push(item);
                kept_entry_ids.push(id);
            }
        }
        self.items = kept_items;
        self.entry_ids = kept_entry_ids;
        self.shuffle_order.retain(|id| kept_ids.contains(id));
        self.history
            .retain(|entry| kept_ids.contains(&entry.entry_id));
        if let Some(replacement) = removed_current_replacement {
            self.current_id = Some(replacement);
        }
        removed_count
    }

    /// Clears all items, selection, shuffle order and history.
    ///
    /// Shuffle enabled state and repeat mode are preserved (like the legacy
    /// `clearMediaItems` which only clears the timeline).
    pub fn clear(&mut self) {
        self.items.clear();
        self.entry_ids.clear();
        self.current_id = None;
        self.shuffle_order.clear();
        self.history.clear();
        self.next_entry_id = 1;
    }

    /// Creates a plain-data snapshot of the queue state.
    pub fn snapshot(&self) -> QueueSnapshot<T>
    where
        T: Clone,
    {
        QueueSnapshot {
            items: self.items.clone(),
            current_index: self.current_index(),
            shuffle_enabled: self.shuffle_enabled,
            shuffle_order: if self.shuffle_enabled {
                self.playback_order_indices()
            } else {
                Vec::new()
            },
            repeat_mode: self.repeat_mode,
            history_indices: self
                .history
                .iter()
                .filter_map(|entry| self.index_of_id(entry.entry_id))
                .collect(),
        }
    }

    /// Restores a queue from a snapshot, validating every index.
    ///
    /// Returns [`QueueError::InvalidSnapshot`] when:
    /// * `current_index` is out of bounds,
    /// * shuffle is enabled and `shuffle_order` is not an exact permutation of
    ///   `0..items.len()`,
    /// * any history index is out of bounds.
    ///
    /// When shuffle is disabled, `shuffle_order` is ignored. Entry ids are
    /// reassigned deterministically as `1..=items.len()`.
    pub fn restore(snapshot: QueueSnapshot<T>) -> Result<Self, QueueError>
    where
        T: Clone,
    {
        let len = snapshot.items.len();
        if let Some(index) = snapshot.current_index {
            if index >= len {
                return Err(QueueError::InvalidSnapshot("current_index out of bounds"));
            }
        }
        if snapshot.shuffle_enabled {
            if snapshot.shuffle_order.len() != len {
                return Err(QueueError::InvalidSnapshot("shuffle_order length mismatch"));
            }
            let mut seen = vec![false; len];
            for &index in &snapshot.shuffle_order {
                if index >= len || seen[index] {
                    return Err(QueueError::InvalidSnapshot(
                        "shuffle_order is not a permutation",
                    ));
                }
                seen[index] = true;
            }
        }
        for &index in &snapshot.history_indices {
            if index >= len {
                return Err(QueueError::InvalidSnapshot("history index out of bounds"));
            }
        }

        let entry_ids: Vec<EntryId> = (1..=len as EntryId).collect();
        let current_id = snapshot.current_index.map(|index| entry_ids[index]);
        let shuffle_order = if snapshot.shuffle_enabled {
            snapshot
                .shuffle_order
                .iter()
                .map(|&index| entry_ids[index])
                .collect()
        } else {
            Vec::new()
        };
        let history = snapshot
            .history_indices
            .iter()
            .map(|&index| HistoryEntry {
                entry_id: entry_ids[index],
                item: snapshot.items[index].clone(),
            })
            .collect();

        Ok(Self {
            items: snapshot.items,
            entry_ids,
            current_id,
            shuffle_enabled: snapshot.shuffle_enabled,
            shuffle_order,
            repeat_mode: snapshot.repeat_mode,
            history,
            next_entry_id: len as EntryId + 1,
        })
    }
}

fn splitmix64(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct Track {
        id: &'static str,
        title: &'static str,
    }

    impl Track {
        fn new(id: &'static str) -> Self {
            Self { id, title: id }
        }
    }

    impl QueueItem for Track {
        fn queue_item_id(&self) -> &str {
            self.id
        }
    }

    fn queue_of(ids: &[&'static str]) -> PlaybackQueue<Track> {
        PlaybackQueue::with_items(ids.iter().map(|&id| Track::new(id)))
    }

    fn titles(queue: &PlaybackQueue<Track>) -> Vec<&'static str> {
        queue.items().iter().map(|track| track.id).collect()
    }

    fn current_title(queue: &PlaybackQueue<Track>) -> Option<&'static str> {
        queue.current().map(|track| track.id)
    }

    #[test]
    fn empty_queue_behaviour() {
        let mut queue: PlaybackQueue<Track> = PlaybackQueue::new();
        assert!(queue.is_empty());
        assert_eq!(queue.len(), 0);
        assert_eq!(queue.current(), None);
        assert_eq!(queue.current_index(), None);
        assert_eq!(queue.peek_next(), None);
        assert_eq!(queue.peek_previous(), None);
        assert!(!queue.has_next());
        assert!(!queue.has_previous());
        assert!(queue.next().is_none());
        assert!(queue.previous().is_none());
        assert!(queue.select_index(0).is_none());
        assert!(queue.remove(0).is_none());
        assert_eq!(
            queue.move_item(0, 0),
            Err(QueueError::IndexOutOfBounds { index: 0, len: 0 })
        );
    }

    #[test]
    fn repeat_mode_cycle_and_parse() {
        assert_eq!(RepeatMode::default(), RepeatMode::Off);
        assert_eq!(RepeatMode::Off.cycle(), RepeatMode::All);
        assert_eq!(RepeatMode::All.cycle(), RepeatMode::One);
        assert_eq!(RepeatMode::One.cycle(), RepeatMode::Off);
        for mode in [RepeatMode::Off, RepeatMode::All, RepeatMode::One] {
            assert_eq!(RepeatMode::parse(mode.as_str()), Some(mode));
            assert_eq!(RepeatMode::parse(&mode.as_str().to_uppercase()), Some(mode));
        }
        assert_eq!(RepeatMode::parse("REPEAT_MODE_OFF"), Some(RepeatMode::Off));
        assert_eq!(RepeatMode::parse("REPEAT_MODE_ALL"), Some(RepeatMode::All));
        assert_eq!(RepeatMode::parse("REPEAT_MODE_ONE"), Some(RepeatMode::One));
        assert_eq!(RepeatMode::parse("NONE"), Some(RepeatMode::Off));
        assert_eq!(RepeatMode::parse("bogus"), None);

        let mut queue = queue_of(&["a"]);
        assert_eq!(queue.cycle_repeat_mode(), RepeatMode::All);
        assert_eq!(queue.cycle_repeat_mode(), RepeatMode::One);
        assert_eq!(queue.cycle_repeat_mode(), RepeatMode::Off);
    }

    #[test]
    fn add_to_queue_selects_first_and_keeps_current() {
        let mut queue: PlaybackQueue<Track> = PlaybackQueue::new();
        let first_id = queue.add_to_queue(Track::new("a"));
        assert_eq!(queue.current_entry_id(), Some(first_id));
        assert_eq!(current_title(&queue), Some("a"));
        let second_id = queue.add_to_queue(Track::new("b"));
        assert_ne!(first_id, second_id);
        assert_eq!(current_title(&queue), Some("a"));
        assert_eq!(titles(&queue), vec!["a", "b"]);
        assert_eq!(queue.add_many([Track::new("c"), Track::new("d")]).len(), 2);
        assert_eq!(titles(&queue), vec!["a", "b", "c", "d"]);
        assert_eq!(queue.entry_ids().len(), 4);
        let unique: HashSet<_> = queue.entry_ids().iter().copied().collect();
        assert_eq!(unique.len(), 4);
    }

    #[test]
    fn natural_next_previous_off_stops_at_edges() {
        let mut queue = queue_of(&["a", "b", "c"]);
        assert_eq!(current_title(&queue), Some("a"));
        assert_eq!(queue.peek_previous(), None);
        assert_eq!(queue.peek_next(), Some(1));
        assert_eq!(queue.next().map(|t| t.id), Some("b"));
        assert_eq!(queue.next().map(|t| t.id), Some("c"));
        assert_eq!(queue.peek_next(), None);
        assert!(!queue.has_next());
        assert_eq!(queue.next().map(|t| t.id), None);
        // End-of-queue failure must not mutate current or history.
        assert_eq!(current_title(&queue), Some("c"));
        assert_eq!(queue.history_len(), 2);
        assert_eq!(queue.previous().map(|t| t.id), Some("b"));
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        assert_eq!(queue.previous(), None);
        assert_eq!(current_title(&queue), Some("a"));
    }

    #[test]
    fn repeat_all_wraps_both_directions() {
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.set_repeat_mode(RepeatMode::All);
        assert_eq!(queue.peek_previous(), Some(2));
        queue.select_index(2);
        assert_eq!(queue.next().map(|t| t.id), Some("a"));
        assert_eq!(queue.next().map(|t| t.id), Some("b"));
        // previous pops history first: history currently [a, c, a?] check actual
        let mut fresh = queue_of(&["a", "b", "c"]);
        fresh.set_repeat_mode(RepeatMode::All);
        assert_eq!(fresh.previous().map(|t| t.id), Some("c"));
        assert_eq!(fresh.previous().map(|t| t.id), Some("b"));
        assert_eq!(fresh.previous().map(|t| t.id), Some("a"));
        assert_eq!(fresh.previous().map(|t| t.id), Some("c"));
    }

    #[test]
    fn repeat_one_keeps_current_and_does_not_fill_history() {
        let mut queue = queue_of(&["a", "b"]);
        queue.set_repeat_mode(RepeatMode::One);
        assert_eq!(queue.peek_next(), Some(0));
        assert_eq!(queue.peek_previous(), Some(0));
        assert_eq!(queue.next().map(|t| t.id), Some("a"));
        assert_eq!(queue.next().map(|t| t.id), Some("a"));
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        assert_eq!(queue.history_len(), 0);
        assert_eq!(current_title(&queue), Some("a"));
    }

    #[test]
    fn history_walks_back_actual_play_order() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.next(); // b, history [a]
        queue.next(); // c, history [a, b]
        assert_eq!(current_title(&queue), Some("c"));
        assert_eq!(queue.history_len(), 2);
        assert_eq!(
            queue.history_items().map(|t| t.id).collect::<Vec<_>>(),
            vec!["a", "b"]
        );
        assert_eq!(queue.previous().map(|t| t.id), Some("b"));
        assert_eq!(queue.history_len(), 1);
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        assert_eq!(queue.history_len(), 0);
        // No history left at start; Off mode does not go further.
        assert_eq!(queue.previous(), None);
        // Explicit selection also records history.
        queue.select_index(3);
        assert_eq!(current_title(&queue), Some("d"));
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        queue.clear_history();
        assert_eq!(queue.history_len(), 0);
    }

    #[test]
    fn select_same_entry_does_not_duplicate_history() {
        let mut queue = queue_of(&["a", "b"]);
        queue.next(); // b, history [a]
        queue.select_index(1); // same b
        assert_eq!(queue.history_len(), 1);
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        assert_eq!(queue.history_len(), 0);
    }

    #[test]
    fn shuffle_keeps_current_first_and_visits_all_once() {
        let mut queue = queue_of(&["a", "b", "c", "d", "e"]);
        queue.select_index(2); // current c
        queue.set_shuffle_enabled_with_seed(true, 12345);
        assert!(queue.is_shuffle_enabled());
        assert_eq!(queue.current_index(), Some(2));
        let order = queue.playback_order_indices();
        assert_eq!(order.len(), 5);
        assert_eq!(
            order[0], 2,
            "current track must stay first in shuffle order"
        );
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4]);
        assert!(order.iter().any(|&i| i != 2));

        // Walk with repeat off: start at c (order[0]), visit remaining 4 once.
        let mut visited = vec![queue.current().unwrap().id];
        while let Some(next) = queue.next() {
            visited.push(next.id);
        }
        visited.sort_unstable();
        assert_eq!(visited, vec!["a", "b", "c", "d", "e"]);
        assert_eq!(queue.peek_next(), None);

        // Disabling shuffle restores natural source order and keeps current.
        let before = queue.current_entry_id();
        queue.set_shuffle_enabled(false);
        assert!(!queue.is_shuffle_enabled());
        assert!(queue.shuffle_order().is_empty());
        assert_eq!(queue.current_entry_id(), before);
        assert_eq!(queue.playback_order_indices(), vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn shuffle_seeded_is_deterministic_and_reshuffle_keeps_current_first() {
        let mut a = queue_of(&["a", "b", "c", "d", "e", "f"]);
        let mut b = queue_of(&["a", "b", "c", "d", "e", "f"]);
        a.set_shuffle_enabled_with_seed(true, 42);
        b.set_shuffle_enabled_with_seed(true, 42);
        assert_eq!(a.playback_order_indices(), b.playback_order_indices());
        assert_eq!(a.playback_order_indices()[0], 0);

        a.select_index(3);
        a.reshuffle_with_seed(99);
        assert_eq!(a.current_index(), Some(3));
        assert_eq!(a.playback_order_indices()[0], 3);
        assert_eq!(a.playback_order_indices().len(), 6);
        // Reshuffle is a no-op while shuffle is disabled.
        let mut plain = queue_of(&["a", "b", "c"]);
        plain.reshuffle_with_seed(7);
        assert!(plain.shuffle_order().is_empty());
    }

    #[test]
    fn shuffle_repeat_all_wraps_and_repeat_one_stays() {
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.set_shuffle_enabled_with_seed(true, 7);
        let order = queue.playback_order_indices();
        queue.set_repeat_mode(RepeatMode::All);
        queue.select_entry_id(queue.entry_id_at(order[2]).unwrap());
        // At last shuffle position -> wraps to first (which is current-selected item
        // when shuffle was created: source index 0 'a').
        assert_eq!(queue.peek_next(), Some(order[0]));
        assert_eq!(queue.next().map(|t| t.id), Some("a"));
        queue.set_repeat_mode(RepeatMode::One);
        assert_eq!(queue.next().map(|t| t.id), Some("a"));
    }

    #[test]
    fn play_next_inserts_after_current_in_source_and_shuffle_order() {
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.select_index(0);
        let id = queue.play_next(Track::new("x"));
        assert_eq!(titles(&queue), vec!["a", "x", "b", "c"]);
        assert_eq!(
            queue.current_entry_id(),
            Some(queue.entry_id_at(0).unwrap())
        );
        assert_eq!(queue.entry_id_at(1), Some(id));
        assert_eq!(queue.next().map(|t| t.id), Some("x"));

        // Shuffle mode: inserted directly after current in shuffle order.
        let mut shuffled = queue_of(&["a", "b", "c", "d"]);
        shuffled.set_shuffle_enabled_with_seed(true, 5);
        let before_order = shuffled.playback_order_indices();
        assert_eq!(before_order[0], 0);
        shuffled.play_next(Track::new("p"));
        let after = shuffled.playback_order_indices();
        assert_eq!(after[0], 0);
        assert_eq!(shuffled.item_at(after[1]).unwrap().id, "p");
        assert_eq!(after.len(), 5);
        // Source list inserted right after current source index 0 too.
        assert_eq!(titles(&shuffled), vec!["a", "p", "b", "c", "d"]);
        assert_eq!(shuffled.next().map(|t| t.id), Some("p"));

        // Empty queue play_next selects the inserted item.
        let mut empty: PlaybackQueue<Track> = PlaybackQueue::new();
        empty.set_shuffle_enabled(true);
        let only = empty.play_next(Track::new("z"));
        assert_eq!(empty.current_entry_id(), Some(only));
        assert_eq!(empty.playback_order_indices(), vec![0]);
    }

    #[test]
    fn add_to_queue_in_shuffle_appends_at_shuffle_end() {
        let mut queue = queue_of(&["a", "b"]);
        queue.set_shuffle_enabled_with_seed(true, 3);
        queue.add_to_queue(Track::new("c"));
        let order = queue.playback_order_indices();
        assert_eq!(order.len(), 3);
        assert_eq!(queue.item_at(*order.last().unwrap()).unwrap().id, "c");
        // Current unchanged.
        assert_eq!(current_title(&queue), Some("a"));
    }

    #[test]
    fn insert_at_bounds_and_positions() {
        let mut queue = queue_of(&["a", "c"]);
        let id = queue.insert_at(1, Track::new("b")).unwrap();
        assert_eq!(titles(&queue), vec!["a", "b", "c"]);
        assert_eq!(queue.entry_id_at(1), Some(id));
        assert_eq!(
            queue.insert_at(4, Track::new("z")),
            Err(QueueError::IndexOutOfBounds { index: 4, len: 3 })
        );

        let mut shuffled = queue_of(&["a", "b"]);
        shuffled.set_shuffle_enabled_with_seed(true, 11);
        let before = shuffled.playback_order_indices();
        let first_source = before[0];
        assert_eq!(shuffled.item_at(first_source).unwrap().id, "a");
        shuffled.insert_at(0, Track::new("front")).unwrap();
        let after = shuffled.playback_order_indices();
        // New source index 0 inserted before what was at source index 0 in shuffle order.
        let old_first_id = shuffled.entry_id_at(1).unwrap();
        let new_first_id = shuffled.entry_id_at(0).unwrap();
        let old_pos = after.iter().position(|&i| i == 1).unwrap();
        let new_pos = after.iter().position(|&i| i == 0).unwrap();
        assert_eq!(new_pos + 1, old_pos);
        assert_ne!(old_first_id, new_first_id);
    }

    #[test]
    fn move_and_swap_keep_current_entry_identity() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.select_index(1); // b
        let current_id = queue.current_entry_id().unwrap();
        queue.move_item(0, 3).unwrap();
        assert_eq!(titles(&queue), vec!["b", "c", "d", "a"]);
        assert_eq!(queue.current_entry_id(), Some(current_id));
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(current_title(&queue), Some("b"));

        queue.move_item(3, 1).unwrap();
        assert_eq!(titles(&queue), vec!["b", "a", "c", "d"]);
        assert_eq!(queue.current_entry_id(), Some(current_id));
        assert_eq!(current_title(&queue), Some("b"));

        assert_eq!(
            queue.move_item(4, 0),
            Err(QueueError::IndexOutOfBounds { index: 4, len: 4 })
        );
        assert_eq!(
            queue.move_item(0, 4),
            Err(QueueError::IndexOutOfBounds { index: 4, len: 4 })
        );

        queue.swap(0, 3).unwrap();
        assert_eq!(titles(&queue), vec!["d", "a", "c", "b"]);
        // b moved to index 3, still current by entry id.
        assert_eq!(queue.current_entry_id(), Some(current_id));
        assert_eq!(queue.current_index(), Some(3));
        assert_eq!(
            queue.swap(0, 9),
            Err(QueueError::IndexOutOfBounds { index: 9, len: 4 })
        );
    }

    #[test]
    fn move_in_playback_order_reorders_shuffle_only() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.set_shuffle_enabled_with_seed(true, 21);
        let source_before = titles(&queue);
        let order_before = queue.playback_order_indices();
        let current_id = queue.current_entry_id().unwrap();
        queue.move_in_playback_order(0, 2).unwrap();
        let order_after = queue.playback_order_indices();
        assert_eq!(order_after[0], order_before[1]);
        assert_eq!(order_after[1], order_before[2]);
        assert_eq!(order_after[2], order_before[0]);
        assert_eq!(titles(&queue), source_before);
        assert_eq!(queue.current_entry_id(), Some(current_id));
        assert_eq!(
            queue.move_in_playback_order(0, 4),
            Err(QueueError::IndexOutOfBounds { index: 4, len: 4 })
        );

        // Disabled shuffle delegates to source move.
        let mut plain = queue_of(&["a", "b", "c"]);
        plain.move_in_playback_order(0, 2).unwrap();
        assert_eq!(titles(&plain), vec!["b", "c", "a"]);
    }

    #[test]
    fn move_item_reorders_next_and_previous_playback_sequence() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.select_index(0); // a
        let current_id = queue.current_entry_id().unwrap();
        queue.move_item(2, 0).unwrap(); // [c, a, b, d]
        assert_eq!(titles(&queue), vec!["c", "a", "b", "d"]);
        assert_eq!(queue.current_entry_id(), Some(current_id));
        assert_eq!(queue.current_index(), Some(1));
        // Sequential playback after a now follows the reordered list: b, then d.
        assert_eq!(queue.peek_next(), Some(2));
        assert_eq!(queue.next().map(|t| t.id), Some("b"));
        assert_eq!(queue.next().map(|t| t.id), Some("d"));
        // Previous goes back through the new order.
        assert_eq!(queue.previous().map(|t| t.id), Some("b"));
        assert_eq!(queue.previous().map(|t| t.id), Some("a"));
        assert_eq!(queue.previous().map(|t| t.id), Some("c"));
    }

    #[test]
    fn move_in_playback_order_changes_the_next_track_played_while_shuffled() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.set_shuffle_enabled_with_seed(true, 21);
        let order_before = queue.playback_order_indices();
        let current_id = queue.current_entry_id().unwrap();
        assert_eq!(order_before[0], queue.current_index().unwrap());
        // Move the third shuffled entry ahead of the second.
        queue.move_in_playback_order(2, 1).unwrap();
        let order_after = queue.playback_order_indices();
        assert_eq!(
            order_after,
            vec![
                order_before[0],
                order_before[2],
                order_before[1],
                order_before[3]
            ]
        );
        assert_eq!(queue.current_entry_id(), Some(current_id));
        let expected_next = queue.item_at(order_after[1]).unwrap().id;
        assert_eq!(queue.next().map(|t| t.id), Some(expected_next));
        assert_eq!(queue.current_index(), Some(order_after[1]));
    }

    #[test]
    fn remove_non_current_and_current_selection_rules() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.select_index(1); // b
        let removed = queue.remove(0);
        assert_eq!(removed.map(|t| t.id), Some("a"));
        assert_eq!(titles(&queue), vec!["b", "c", "d"]);
        assert_eq!(current_title(&queue), Some("b"));

        // Removing current b selects next c.
        let removed = queue.remove(0);
        assert_eq!(removed.map(|t| t.id), Some("b"));
        assert_eq!(current_title(&queue), Some("c"));
        assert_eq!(titles(&queue), vec!["c", "d"]);

        // Removing current at end falls back to previous.
        queue.select_index(1); // d
        let removed = queue.remove(1);
        assert_eq!(removed.map(|t| t.id), Some("d"));
        assert_eq!(current_title(&queue), Some("c"));

        // Removing last remaining item clears selection.
        let removed = queue.remove(0);
        assert_eq!(removed.map(|t| t.id), Some("c"));
        assert_eq!(queue.current(), None);
        assert!(queue.is_empty());
        assert_eq!(queue.remove(0), None);

        // Repeat all wraps to first entry when removing current at end.
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.set_repeat_mode(RepeatMode::All);
        queue.select_index(2);
        queue.remove(2);
        assert_eq!(current_title(&queue), Some("a"));
    }

    #[test]
    fn remove_current_in_shuffle_follows_shuffle_order() {
        let mut queue = queue_of(&["a", "b", "c", "d"]);
        queue.set_shuffle_enabled_with_seed(true, 9);
        let order = queue.playback_order_indices();
        // Select first shuffle entry (source index 0 'a') then remove it.
        let current_id = queue.current_entry_id().unwrap();
        let expected_next_source = order[1];
        let expected_next_id = queue.entry_id_at(expected_next_source).unwrap();
        queue.remove_by_id(current_id);
        assert_eq!(queue.current_entry_id(), Some(expected_next_id));
        assert_eq!(queue.playback_order_indices().len(), 3);
        let mut sorted = queue.playback_order_indices();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]);
    }

    #[test]
    fn duplicate_tracks_are_distinct_entries() {
        let mut queue = queue_of(&["dup", "x", "dup", "y", "dup"]);
        assert_eq!(queue.duplicate_indices(), vec![2, 4]);
        let ids: Vec<_> = queue.entry_ids().to_vec();
        assert_eq!(ids.len(), 5);
        let unique: HashSet<_> = ids.iter().copied().collect();
        assert_eq!(unique.len(), 5);

        // Select the second duplicate specifically.
        queue.select_index(2);
        assert_eq!(queue.current_entry_id(), Some(ids[2]));
        queue.move_item(2, 4).unwrap();
        assert_eq!(queue.current_entry_id(), Some(ids[2]));
        assert_eq!(queue.current_index(), Some(4));
        assert_eq!(titles(&queue), vec!["dup", "x", "y", "dup", "dup"]);

        // Removing the other duplicate does not affect the selected one.
        queue.remove(0);
        assert_eq!(queue.current_entry_id(), Some(ids[2]));
        assert_eq!(titles(&queue), vec!["x", "y", "dup", "dup"]);
    }

    #[test]
    fn remove_duplicates_keeps_first_and_maps_current() {
        let mut queue = queue_of(&["a", "b", "a", "c", "b", "a"]);
        let order = queue.playback_order_indices();
        assert_eq!(order.len(), 6);
        // Select the later duplicate "a" at index 2.
        queue.select_index(2);
        assert_eq!(queue.current_index(), Some(2));
        let removed = queue.remove_duplicates();
        assert_eq!(removed, 3);
        assert_eq!(titles(&queue), vec!["a", "b", "c"]);
        assert_eq!(queue.current_index(), Some(0));
        assert_eq!(current_title(&queue), Some("a"));
        assert!(queue.duplicate_indices().is_empty());
        assert_eq!(queue.remove_duplicates(), 0);

        // Entry ids remain unique and shuffle order stays valid.
        let mut shuffled = queue_of(&["a", "b", "a", "c", "b"]);
        shuffled.set_shuffle_enabled_with_seed(true, 13);
        shuffled.select_index(2); // duplicate a
        let removed = shuffled.remove_duplicates();
        assert_eq!(removed, 2);
        let current = shuffled.current().unwrap();
        assert_eq!(current.id, "a");
        assert_eq!(shuffled.current_index(), Some(0));
        let mut sorted = shuffled.playback_order_indices();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2]);
        assert_eq!(shuffled.playback_order_indices().len(), 3);
    }

    #[test]
    fn clear_resets_content_but_preserves_modes() {
        let mut queue = queue_of(&["a", "b"]);
        queue.set_repeat_mode(RepeatMode::All);
        queue.set_shuffle_enabled_with_seed(true, 4);
        queue.next();
        queue.clear();
        assert!(queue.is_empty());
        assert_eq!(queue.current(), None);
        assert_eq!(queue.history_len(), 0);
        assert!(queue.shuffle_order().is_empty());
        assert!(queue.is_shuffle_enabled());
        assert_eq!(queue.repeat_mode(), RepeatMode::All);
        // Adding after clear works and rebuilds shuffle order safely.
        queue.add_to_queue(Track::new("z"));
        assert_eq!(current_title(&queue), Some("z"));
        assert_eq!(queue.playback_order_indices(), vec![0]);
    }

    #[test]
    fn snapshot_restore_roundtrip() {
        let mut queue = queue_of(&["a", "b", "a", "c", "d"]);
        queue.select_index(1);
        queue.set_shuffle_enabled_with_seed(true, 77);
        queue.play_next(Track::new("p"));
        queue.next(); // push b to history
        let current_id = queue.current_entry_id().unwrap();
        let snapshot = queue.snapshot();

        assert_eq!(snapshot.items.len(), 6);
        assert!(snapshot.current_index.is_some());
        assert!(snapshot.shuffle_enabled);
        assert_eq!(snapshot.shuffle_order.len(), 6);
        assert_eq!(snapshot.repeat_mode, RepeatMode::Off);
        assert!(!snapshot.history_indices.is_empty());

        let restored = PlaybackQueue::restore(snapshot.clone()).unwrap();
        assert_eq!(titles(&restored), titles(&queue));
        assert_eq!(restored.current_index(), queue.current_index());
        assert_eq!(
            restored
                .item_by_id(restored.current_entry_id().unwrap())
                .map(|t| t.id),
            queue.item_by_id(current_id).map(|t| t.id)
        );
        assert_eq!(restored.is_shuffle_enabled(), queue.is_shuffle_enabled());
        assert_eq!(
            restored.playback_order_indices(),
            queue.playback_order_indices()
        );
        assert_eq!(restored.repeat_mode(), queue.repeat_mode());
        assert_eq!(
            restored.history_items().map(|t| t.id).collect::<Vec<_>>(),
            queue.history_items().map(|t| t.id).collect::<Vec<_>>()
        );
        assert_eq!(restored.snapshot(), snapshot);

        // Restored navigation behaves the same (including history previous).
        let mut restored_mut = restored;
        let mut original_mut = PlaybackQueue::restore(snapshot).unwrap();
        assert_eq!(
            restored_mut.previous().map(|t| t.id),
            original_mut.previous().map(|t| t.id)
        );
        assert_eq!(
            restored_mut.next().map(|t| t.id),
            original_mut.next().map(|t| t.id)
        );
    }

    #[test]
    fn snapshot_restore_validates_state() {
        let snapshot = QueueSnapshot {
            items: vec![Track::new("a"), Track::new("b")],
            current_index: Some(2),
            shuffle_enabled: false,
            shuffle_order: Vec::new(),
            repeat_mode: RepeatMode::Off,
            history_indices: Vec::new(),
        };
        assert_eq!(
            PlaybackQueue::restore(snapshot).unwrap_err(),
            QueueError::InvalidSnapshot("current_index out of bounds")
        );

        let bad_shuffle = QueueSnapshot {
            items: vec![Track::new("a"), Track::new("b")],
            current_index: Some(0),
            shuffle_enabled: true,
            shuffle_order: vec![0, 0],
            repeat_mode: RepeatMode::Off,
            history_indices: Vec::new(),
        };
        assert_eq!(
            PlaybackQueue::restore(bad_shuffle).unwrap_err(),
            QueueError::InvalidSnapshot("shuffle_order is not a permutation")
        );

        let bad_history = QueueSnapshot {
            items: vec![Track::new("a")],
            current_index: Some(0),
            shuffle_enabled: false,
            shuffle_order: Vec::new(),
            repeat_mode: RepeatMode::Off,
            history_indices: vec![3],
        };
        assert_eq!(
            PlaybackQueue::restore(bad_history).unwrap_err(),
            QueueError::InvalidSnapshot("history index out of bounds")
        );

        // Shuffle order is ignored when shuffle is disabled.
        let ignored_order = QueueSnapshot {
            items: vec![Track::new("a"), Track::new("b")],
            current_index: Some(1),
            shuffle_enabled: false,
            shuffle_order: vec![99],
            repeat_mode: RepeatMode::All,
            history_indices: vec![0],
        };
        let restored = PlaybackQueue::restore(ignored_order).unwrap();
        assert_eq!(current_title(&restored), Some("b"));
        assert!(restored.shuffle_order().is_empty());
        assert_eq!(restored.playback_order_indices(), vec![0, 1]);
        assert_eq!(
            restored.history_items().map(|t| t.id).collect::<Vec<_>>(),
            vec!["a"]
        );
        assert_eq!(restored.repeat_mode(), RepeatMode::All);
    }

    #[test]
    fn from_items_start_index_edge_cases() {
        let queue = PlaybackQueue::from_items([Track::new("a"), Track::new("b")], Some(1));
        assert_eq!(current_title(&queue), Some("b"));
        let out_of_range = PlaybackQueue::from_items([Track::new("a")], Some(5));
        assert_eq!(out_of_range.current(), None);
        assert_eq!(out_of_range.len(), 1);
        let empty: PlaybackQueue<Track> = PlaybackQueue::with_items([]);
        assert_eq!(empty.current(), None);
        assert!(empty.is_empty());
        let none = PlaybackQueue::from_items([Track::new("a"), Track::new("b")], None);
        assert_eq!(none.current(), None);
        // next() with no current selects first track of playback order.
        let mut none = none;
        assert_eq!(none.next().map(|t| t.id), Some("a"));
    }

    #[test]
    fn select_entry_id_rejects_stale_ids() {
        let mut queue = queue_of(&["a", "b"]);
        let stale = queue.entry_id_at(1).unwrap();
        queue.remove(1);
        assert!(queue.select_entry_id(stale).is_none());
        assert_eq!(current_title(&queue), Some("a"));
        assert!(queue.item_by_id(stale).is_none());
    }

    #[test]
    fn shuffled_add_and_play_next_maintain_permutation() {
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.set_shuffle_enabled_with_seed(true, 123);
        queue.add_to_queue(Track::new("d"));
        queue.play_next(Track::new("e"));
        queue.insert_at(2, Track::new("f")).unwrap();
        let order = queue.playback_order_indices();
        assert_eq!(order.len(), 6);
        let mut sorted = order.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3, 4, 5]);
        // Walk every item once with repeat off.
        let mut seen = vec![queue.current().unwrap().id];
        while let Some(next) = queue.next() {
            seen.push(next.id);
        }
        seen.sort_unstable();
        assert_eq!(seen, vec!["a", "b", "c", "d", "e", "f"]);
    }

    #[test]
    fn history_is_purged_when_entry_removed() {
        let mut queue = queue_of(&["a", "b", "c"]);
        queue.next(); // b, history [a]
        queue.next(); // c, history [a, b]
        let id_a = queue.entry_id_at(0).unwrap();
        let id_b = queue.entry_id_at(1).unwrap();
        queue.remove_by_id(id_a);
        assert_eq!(queue.history_len(), 1);
        assert_eq!(queue.history_entries()[0].entry_id, id_b);
        // previous returns b (valid), then no history left; at start of list in Off -> None.
        assert_eq!(queue.previous().map(|t| t.id), Some("b"));
        assert_eq!(queue.history_len(), 0);
    }
}
