//! String interning with cached hash.
//!
//! [`LuaString`] stores an immutable byte sequence with a precomputed hash.
//! All strings are interned through a [`StringTable`]: creating a string
//! that already exists returns the existing `GcRef` instead of allocating
//! a new one. This makes string equality an O(1) index comparison.
//!
//! ## Hash Algorithm
//!
//! The hash matches PUC-Rio's algorithm from `lstring.c`: seed with the
//! string length, then XOR-fold sampled characters walking backward with
//! step `(len >> 5) + 1`. For strings <= 31 bytes, every character is
//! hashed. For longer strings, approximately 32 characters are sampled.
//!
//! ## Interning Table
//!
//! [`StringTable`] is a power-of-2 hash table that maps string content
//! to `GcRef<LuaString>`. It starts at 32 buckets (`MINSTRTABSIZE`)
//! and doubles when the load factor exceeds 1.0.

use std::collections::HashMap;
use std::fmt;
use std::hash::{BuildHasherDefault, Hasher};

use super::gc::Color;
use super::gc::arena::{Arena, GcRef};
use super::gc::trace::Trace;

// ---------------------------------------------------------------------------
// LuaString
// ---------------------------------------------------------------------------

const INLINE_STRING_MAX: usize = 30;

enum StringRepr {
    Inline {
        len: u8,
        bytes: [u8; INLINE_STRING_MAX],
    },
    Heap(Box<[u8]>),
}

/// A GC-managed Lua string with a cached hash.
///
/// Strings are immutable after creation. The `hash` field is precomputed
/// by [`lua_hash`] and cached for O(1) hash lookups. String content may
/// contain embedded null bytes (Lua strings are length-delimited, not
/// null-terminated). Short strings store their bytes inline to avoid a
/// separate heap allocation and a second cache-line load.
pub struct LuaString {
    /// Precomputed hash (PUC-Rio algorithm).
    hash: u32,
    repr: StringRepr,
}

impl LuaString {
    /// Creates a new `LuaString` from raw bytes with the given precomputed hash.
    ///
    /// This is an internal constructor. Use [`StringTable::intern`] for
    /// proper interning and deduplication.
    #[inline(always)]
    pub(crate) fn new(data: &[u8], hash: u32) -> Self {
        let repr = if data.len() <= INLINE_STRING_MAX {
            let mut bytes = [0u8; INLINE_STRING_MAX];
            bytes[..data.len()].copy_from_slice(data);
            StringRepr::Inline {
                len: data.len() as u8,
                bytes,
            }
        } else {
            StringRepr::Heap(data.into())
        };
        Self { hash, repr }
    }

    pub(crate) fn from_vec(data: Vec<u8>, hash: u32) -> Self {
        if data.len() <= INLINE_STRING_MAX {
            return Self::new(&data, hash);
        }
        Self {
            hash,
            repr: StringRepr::Heap(data.into_boxed_slice()),
        }
    }

    /// Returns the precomputed hash value.
    #[inline]
    pub fn hash(&self) -> u32 {
        self.hash
    }

    /// Returns the string content as a byte slice.
    #[inline]
    pub fn data(&self) -> &[u8] {
        match &self.repr {
            StringRepr::Inline { len, bytes } => &bytes[..*len as usize],
            StringRepr::Heap(data) => data,
        }
    }

    /// Returns the length of the string in bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.data().len()
    }

    /// Returns `true` if the string is empty.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.data().is_empty()
    }

    /// Returns the string content as a `&str` if it is valid UTF-8.
    pub fn as_str(&self) -> Option<&str> {
        std::str::from_utf8(self.data()).ok()
    }
}

impl PartialEq for LuaString {
    /// Two `LuaString` values are equal if they have the same hash and
    /// identical byte content. In practice, interned strings are compared
    /// by `GcRef` identity (O(1)); this content comparison is a fallback
    /// for the interning lookup itself.
    fn eq(&self, other: &Self) -> bool {
        self.hash == other.hash && bytes_equal(self.data(), other.data())
    }
}

/// Compares byte slices inline so short interned strings avoid the libc
/// `memcmp` call overhead during hash-table probes.
#[inline(always)]
fn bytes_equal(left: &[u8], right: &[u8]) -> bool {
    let len = left.len();
    if len != right.len() {
        return false;
    }
    let mut index = 0;
    while index + 8 <= len {
        let a = u64::from_ne_bytes(left[index..index + 8].try_into().unwrap());
        let b = u64::from_ne_bytes(right[index..index + 8].try_into().unwrap());
        if a != b {
            return false;
        }
        index += 8;
    }
    while index < len {
        if left[index] != right[index] {
            return false;
        }
        index += 1;
    }
    true
}

impl Eq for LuaString {}

impl fmt::Debug for LuaString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.as_str() {
            Some(s) => write!(f, "LuaString({s:?})"),
            None => write!(f, "LuaString({:?})", self.data()),
        }
    }
}

impl fmt::Display for LuaString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(s) = self.as_str() {
            write!(f, "{s}")
        } else {
            // Non-UTF-8 strings: write bytes as lossy.
            let s = String::from_utf8_lossy(self.data());
            write!(f, "{s}")
        }
    }
}

impl Trace for LuaString {
    /// No-op: strings contain no GC references.
    fn trace(&self) {}

    fn needs_trace(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Hash algorithm (PUC-Rio lstring.c)
// ---------------------------------------------------------------------------

/// Compute the PUC-Rio Lua 5.1.1 string hash.
///
/// Algorithm from `luaS_newlstr` in `lstring.c`:
///
/// 1. Seed `h` with the string length.
/// 2. Compute step = `(len >> 5) + 1`.
/// 3. Walk backward from the end, XOR-folding sampled characters:
///    `h = h ^ ((h << 5) + (h >> 2) + byte)`.
///
/// For strings <= 31 bytes, every character is hashed (step = 1).
/// For longer strings, approximately 32 characters are sampled.
#[inline(always)]
fn hash_step(h: u32, byte: u8) -> u32 {
    h ^ (h << 5).wrapping_add(h >> 2).wrapping_add(u32::from(byte))
}

#[inline]
pub fn lua_hash(data: &[u8]) -> u32 {
    let len = data.len();
    let mut h = len as u32;
    let step = (len >> 5) + 1;
    if step == 1 {
        let mut i = len;
        while i >= 4 {
            h = hash_step(h, data[i - 1]);
            h = hash_step(h, data[i - 2]);
            h = hash_step(h, data[i - 3]);
            h = hash_step(h, data[i - 4]);
            i -= 4;
        }
        while i > 0 {
            i -= 1;
            h = hash_step(h, data[i]);
        }
        return h;
    }
    let mut l1 = len;
    while l1 >= step {
        h = hash_step(h, data[l1 - 1]);
        l1 -= step;
    }
    h
}

// ---------------------------------------------------------------------------
// StringTable
// ---------------------------------------------------------------------------

/// Minimum number of buckets (matches PUC-Rio's `MINSTRTABSIZE`).
const MIN_STR_TAB_SIZE: usize = 32;

/// String interning table.
///
/// Maps string content to `GcRef<LuaString>` using a power-of-2 hash
/// table. Each bucket is a `Vec` of references whose hashes map to that
/// bucket index. The table doubles when the count exceeds the number of
/// buckets (100% load factor, matching PUC-Rio).
#[derive(Clone, Copy)]
struct StringSlot {
    hash: u32,
    entry: Option<GcRef<LuaString>>,
}

impl StringSlot {
    const EMPTY: Self = Self {
        hash: 0,
        entry: None,
    };
}

/// String interning table using open addressing with linear probing.
///
/// Each slot keeps the string's Lua hash next to its reference so probes
/// only touch the contiguous slot array until a hash matches. The logical
/// bucket count is half the physical slot count, keeping the load factor at
/// or below 0.5 and preserving the existing growth and shrink thresholds.
#[derive(Clone, Copy)]
struct SubstringCacheEntry {
    source: GcRef<LuaString>,
    result: GcRef<LuaString>,
    start: u32,
    end: u32,
    epoch: u64,
}

pub struct StringTable {
    substring_cache: [Option<SubstringCacheEntry>; 64],
    slots: Vec<StringSlot>,
    bucket_count: usize,
    count: usize,
    short_cache: Vec<ShortCacheSet>,
    cache_epoch: u64,
    cache_white: Option<Color>,
}

const SHORT_CACHE_SETS: usize = 131072;
const SHORT_CACHE_BITS: u32 = 17;
const SHORT_CACHE_MAX: usize = 32;

#[repr(align(64))]
#[derive(Clone, Copy)]
struct ShortCacheSet {
    epoch: u64,
    hash: u32,
    len: u32,
    value: Option<GcRef<LuaString>>,
    bytes: [u8; SHORT_CACHE_MAX],
}

impl ShortCacheSet {
    const EMPTY: Self = Self {
        epoch: 0,
        hash: 0,
        len: 0,
        value: None,
        bytes: [0; SHORT_CACHE_MAX],
    };
}

/// Revives a string the collector marked dead but has not swept yet.
///
/// After the atomic phase flips `current_white`, unreached objects carry the
/// other white until swept. Handing such a string back from the intern table
/// without recoloring lets the sweep free it while it is in use (PUC-Rio
/// `luaS_newlstr` does `changewhite` for the same reason). Sweeps reset
/// survivors to `current_white`, so the other white always means dead.
#[inline]
fn resurrect_if_dead(arena: &mut Arena<LuaString>, r: GcRef<LuaString>, current_white: Color) {
    if arena.color(r) == Some(current_white.other_white()) {
        arena.set_color(r, current_white);
    }
}

impl StringTable {
    /// Creates a new string table with `MINSTRTABSIZE` (32) buckets.
    pub fn new() -> Self {
        let bucket_count = MIN_STR_TAB_SIZE;
        Self {
            slots: vec![StringSlot::EMPTY; bucket_count * 2],
            bucket_count,
            count: 0,
            short_cache: Vec::new(),
            substring_cache: [None; 64],
            cache_epoch: 0,
            cache_white: None,
        }
    }

    #[inline]
    fn short_cache_set(hash: u32) -> usize {
        (hash.wrapping_mul(0x9E37_79B1) >> (32 - SHORT_CACHE_BITS)) as usize
    }

    #[inline(always)]
    fn find_short_cache(
        &mut self,
        hash: u32,
        data: &[u8],
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        let len = data.len();
        if len > SHORT_CACHE_MAX || self.short_cache.is_empty() {
            return None;
        }
        let epoch = self.cache_epoch;
        let set = &mut self.short_cache[Self::short_cache_set(hash)];
        let r = set.value?;
        if set.hash != hash || set.len != len as u32 || !bytes_equal(&set.bytes[..len], data) {
            return None;
        }
        if set.epoch != epoch {
            let Some(color) = arena.color(r) else {
                set.value = None;
                return None;
            };
            if color == current_white.other_white() {
                arena.set_color(r, current_white);
            }
            set.epoch = epoch;
        }
        Some(r)
    }

    #[inline(always)]
    fn store_short_cache(&mut self, hash: u32, data: &[u8], value: GcRef<LuaString>) {
        let len = data.len();
        if len > SHORT_CACHE_MAX {
            return;
        }
        if self.short_cache.is_empty() {
            self.short_cache = vec![ShortCacheSet::EMPTY; SHORT_CACHE_SETS];
        }
        let set = &mut self.short_cache[Self::short_cache_set(hash)];
        set.epoch = self.cache_epoch;
        set.hash = hash;
        set.len = len as u32;
        set.value = Some(value);
        set.bytes[..len].copy_from_slice(data);
    }

    #[inline]
    fn store_short_cache_arena(
        &mut self,
        hash: u32,
        arena: &Arena<LuaString>,
        value: GcRef<LuaString>,
    ) {
        if let Some(string) = arena.get(value)
            && string.data().len() <= SHORT_CACHE_MAX
        {
            self.store_short_cache(hash, string.data(), value);
        }
    }

    /// Probes the intern table for existing content and returns the match
    /// plus the insertion index when absent.
    #[inline(always)]
    fn probe_interned_slot(
        &self,
        hash: u32,
        data: &[u8],
        arena: &Arena<LuaString>,
    ) -> (Option<GcRef<LuaString>>, usize) {
        let mask = self.slots.len() - 1;
        let mut index = (hash as usize) & mask;
        loop {
            let slot = &self.slots[index];
            let Some(r) = slot.entry else {
                return (None, index);
            };
            if slot.hash == hash
                && let Some(s) = arena.get(r)
                && bytes_equal(s.data(), data)
            {
                return (Some(r), index);
            }
            index = (index + 1) & mask;
        }
    }

    /// Inserts a live slot into `slots` at its hash probe position.
    fn insert_slot(slots: &mut [StringSlot], slot: StringSlot) {
        let mask = slots.len() - 1;
        let mut index = (slot.hash as usize) & mask;
        while slots[index].entry.is_some() {
            index = (index + 1) & mask;
        }
        slots[index] = slot;
    }

    /// Records a GC white flip so cache entries revalidate lazily.
    #[inline]
    pub fn on_white_flip(&mut self) {
        self.cache_white = None;
        self.cache_epoch = self.cache_epoch.wrapping_add(1);
    }

    #[inline]
    fn sync_cache_white(&mut self, current_white: Color) {
        if self.cache_white != Some(current_white) {
            self.cache_epoch = self.cache_epoch.wrapping_add(1);
            self.cache_white = Some(current_white);
        }
    }

    #[inline]
    fn store_substring_cache(
        &mut self,
        slot: usize,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        result: GcRef<LuaString>,
    ) {
        if start <= u32::MAX as usize && end <= u32::MAX as usize {
            self.substring_cache[slot] = Some(SubstringCacheEntry {
                source,
                result,
                start: start as u32,
                end: end as u32,
                epoch: self.cache_epoch,
            });
        }
    }

    #[inline]
    fn substring_slot(source: GcRef<LuaString>, start: usize, end: usize) -> usize {
        ((source.index() as usize) ^ start ^ end) & 63
    }

    /// Interns a string: returns the existing `GcRef` if the same content
    /// exists, otherwise allocates a new `LuaString` in the arena.
    ///
    /// `current_white` is the GC color assigned to newly allocated strings.
    pub fn intern(
        &mut self,
        data: &[u8],
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> GcRef<LuaString> {
        let hash = lua_hash(data);
        self.intern_hashed(data, hash, arena, current_white)
    }

    /// Interns a string using a caller-provided cached Lua hash.
    pub fn intern_hashed(
        &mut self,
        data: &[u8],
        hash: u32,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> GcRef<LuaString> {
        self.sync_cache_white(current_white);
        if let Some(r) = self.find_short_cache(hash, data, arena, current_white) {
            return r;
        }
        let mask = self.slots.len() - 1;
        let mut index = (hash as usize) & mask;
        loop {
            let slot = self.slots[index];
            let Some(r) = slot.entry else {
                break;
            };
            if slot.hash == hash
                && let Some(s) = arena.get(r)
                && bytes_equal(s.data(), data)
            {
                resurrect_if_dead(arena, r, current_white);
                self.store_short_cache(hash, data, r);
                return r;
            }
            index = (index + 1) & mask;
        }

        let r = arena.alloc(LuaString::new(data, hash), current_white);
        self.slots[index] = StringSlot {
            hash,
            entry: Some(r),
        };
        self.count += 1;
        if self.count > self.bucket_count {
            self.grow(arena);
        }
        self.store_short_cache(hash, data, r);
        r
    }

    /// Interns an owned byte vector using a caller-provided cached Lua hash.
    ///
    /// Existing strings are still deduplicated by content. When the string is
    /// new, the vector is moved into the arena allocation instead of copied.
    pub fn intern_hashed_owned(
        &mut self,
        data: Vec<u8>,
        hash: u32,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> GcRef<LuaString> {
        self.sync_cache_white(current_white);
        if let Some(r) = self.find_short_cache(hash, &data, arena, current_white) {
            return r;
        }
        let mask = self.slots.len() - 1;
        let mut index = (hash as usize) & mask;
        loop {
            let slot = self.slots[index];
            let Some(r) = slot.entry else {
                break;
            };
            if slot.hash == hash
                && let Some(s) = arena.get(r)
                && bytes_equal(s.data(), &data)
            {
                resurrect_if_dead(arena, r, current_white);
                self.store_short_cache(hash, &data, r);
                return r;
            }
            index = (index + 1) & mask;
        }

        let r = arena.alloc(LuaString::from_vec(data, hash), current_white);
        self.slots[index] = StringSlot {
            hash,
            entry: Some(r),
        };
        self.count += 1;
        if self.count > self.bucket_count {
            self.grow(arena);
        }
        self.store_short_cache_arena(hash, arena, r);
        r
    }

    /// Interns a slice of an existing interned string without copying it
    /// on a deduplication hit.
    #[inline]
    pub fn intern_subslice(
        &mut self,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        if end < start {
            return None;
        }
        self.sync_cache_white(current_white);
        let cache_slot = Self::substring_slot(source, start, end);
        if let Some(r) =
            self.lookup_substring_cache(source, start, end, cache_slot, arena, current_white)
        {
            return Some(r);
        }
        if end - start <= INLINE_STRING_MAX {
            return self.intern_short_subslice(
                source,
                start,
                end,
                cache_slot,
                arena,
                current_white,
            );
        }
        self.intern_long_subslice(source, start, end, cache_slot, arena, current_white)
    }

    #[inline(always)]
    fn lookup_substring_cache(
        &mut self,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        cache_slot: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        if start > u32::MAX as usize || end > u32::MAX as usize {
            return None;
        }
        let entry = self.substring_cache[cache_slot]?;
        if entry.source != source || entry.start != start as u32 || entry.end != end as u32 {
            return None;
        }
        if entry.epoch == self.cache_epoch {
            return Some(entry.result);
        }
        self.revalidate_substring_cache(cache_slot, entry, arena, current_white)
    }

    #[inline(always)]
    fn revalidate_substring_cache(
        &mut self,
        cache_slot: usize,
        entry: SubstringCacheEntry,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        let Some(color) = arena.color(entry.result) else {
            self.substring_cache[cache_slot] = None;
            return None;
        };
        if color == current_white.other_white() {
            arena.set_color(entry.result, current_white);
        }
        self.substring_cache[cache_slot] = Some(SubstringCacheEntry {
            epoch: self.cache_epoch,
            ..entry
        });
        Some(entry.result)
    }

    #[inline(always)]
    fn intern_short_subslice(
        &mut self,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        cache_slot: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        let mut buf = [0u8; INLINE_STRING_MAX];
        let len = end - start;
        buf[..len].copy_from_slice(&arena.get(source)?.data()[start..end]);
        let data = &buf[..len];
        let hash = lua_hash(data);
        let (found, insert_index) = self.probe_interned_slot(hash, data, arena);
        if let Some(r) = found {
            let r =
                self.record_subslice_hit(r, cache_slot, source, start, end, arena, current_white);
            return Some(r);
        }
        let r = self.insert_subslice(
            LuaString::new(data, hash),
            hash,
            insert_index,
            arena,
            current_white,
        );
        self.store_substring_cache(cache_slot, source, start, end, r);
        Some(r)
    }

    #[inline(always)]
    fn intern_long_subslice(
        &mut self,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        cache_slot: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> Option<GcRef<LuaString>> {
        let (hash, found, insert_index) = {
            let data = &arena.get(source)?.data()[start..end];
            let hash = lua_hash(data);
            let (found, index) = self.probe_interned_slot(hash, data, arena);
            (hash, found, index)
        };
        if let Some(r) = found {
            let r =
                self.record_subslice_hit(r, cache_slot, source, start, end, arena, current_white);
            return Some(r);
        }
        let string = {
            let s = arena.get(source)?;
            LuaString::new(&s.data()[start..end], hash)
        };
        let r = self.insert_subslice(string, hash, insert_index, arena, current_white);
        self.store_substring_cache(cache_slot, source, start, end, r);
        Some(r)
    }

    #[inline(always)]
    fn record_subslice_hit(
        &mut self,
        r: GcRef<LuaString>,
        cache_slot: usize,
        source: GcRef<LuaString>,
        start: usize,
        end: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> GcRef<LuaString> {
        resurrect_if_dead(arena, r, current_white);
        self.store_substring_cache(cache_slot, source, start, end, r);
        r
    }

    #[inline(always)]
    fn insert_subslice(
        &mut self,
        string: LuaString,
        hash: u32,
        insert_index: usize,
        arena: &mut Arena<LuaString>,
        current_white: Color,
    ) -> GcRef<LuaString> {
        let r = arena.alloc(string, current_white);
        self.slots[insert_index] = StringSlot {
            hash,
            entry: Some(r),
        };
        self.count += 1;
        if self.count > self.bucket_count {
            self.grow(arena);
        }
        r
    }

    /// Returns the number of interned strings.
    #[inline]
    pub fn count(&self) -> usize {
        self.count
    }

    /// Returns the number of logical buckets.
    #[inline]
    pub fn bucket_count(&self) -> usize {
        self.bucket_count
    }

    /// Ensures the table can accept `additional` new strings without
    /// repeated growth.
    pub fn reserve(&mut self, additional: usize, arena: &Arena<LuaString>) {
        let needed = self.count.saturating_add(additional);
        if needed <= self.bucket_count {
            return;
        }
        let new_size = needed
            .next_power_of_two()
            .saturating_mul(2)
            .max(MIN_STR_TAB_SIZE);
        self.rehash(new_size, arena);
    }

    /// Doubles the bucket count and rehashes all entries.
    fn grow(&mut self, arena: &Arena<LuaString>) {
        let new_size = self.bucket_count.saturating_mul(2);
        if new_size <= self.bucket_count {
            return;
        }
        self.rehash(new_size, arena);
    }

    /// Shrinks the table if the load factor is below 25%.
    ///
    /// Called after GC sweep to reclaim bucket memory. Does not shrink
    /// below `MINSTRTABSIZE * 2` (64 buckets, matching PUC-Rio).
    pub fn maybe_shrink(&mut self, arena: &Arena<LuaString>) {
        if self.count < self.bucket_count / 4 && self.bucket_count > MIN_STR_TAB_SIZE * 2 {
            self.rehash(self.bucket_count / 2, arena);
        }
    }

    /// Removes a `GcRef` from its bucket and from the lookup caches.
    ///
    /// Called during GC sweep when a string is collected. Decrements the
    /// count. The caller is responsible for freeing the arena slot.
    pub fn remove(&mut self, r: GcRef<LuaString>, arena: &Arena<LuaString>) {
        let Some(string) = arena.get(r) else {
            return;
        };
        let hash = string.hash();
        let mut found = false;
        let mut new_slots = vec![StringSlot::EMPTY; self.slots.len()];
        for &slot in &self.slots {
            let Some(entry) = slot.entry else {
                continue;
            };
            if entry == r {
                found = true;
            } else {
                Self::insert_slot(&mut new_slots, slot);
            }
        }
        if found {
            self.slots = new_slots;
            self.count -= 1;
        }
        self.invalidate_short_cache_ref(hash, r);
        self.invalidate_substring_cache_ref(r);
    }

    /// Retains only entries for which `predicate` returns `true`.
    ///
    /// Used by the GC sweep phase to remove entries whose arena slots
    /// have been freed.
    pub fn retain<F>(&mut self, predicate: F)
    where
        F: Fn(GcRef<LuaString>) -> bool,
    {
        let mut new_slots = vec![StringSlot::EMPTY; self.slots.len()];
        let mut count = 0usize;
        let mut removed = false;
        for index in 0..self.slots.len() {
            let slot = self.slots[index];
            let Some(entry) = slot.entry else {
                continue;
            };
            if predicate(entry) {
                Self::insert_slot(&mut new_slots, slot);
                count += 1;
            } else {
                removed = true;
                self.invalidate_short_cache_ref(slot.hash, entry);
            }
        }
        if removed {
            self.substring_cache = [None; 64];
            self.cache_epoch = self.cache_epoch.wrapping_add(1);
        }
        self.slots = new_slots;
        self.count = count;
    }

    fn invalidate_short_cache_ref(&mut self, hash: u32, r: GcRef<LuaString>) {
        if self.short_cache.is_empty() {
            return;
        }
        let set = &mut self.short_cache[Self::short_cache_set(hash)];
        if set.value == Some(r) {
            set.value = None;
        }
    }

    fn invalidate_substring_cache_ref(&mut self, r: GcRef<LuaString>) {
        for entry in &mut self.substring_cache {
            if entry.is_some_and(|entry| entry.source == r || entry.result == r) {
                *entry = None;
            }
        }
    }

    /// Removes intern table entries that reference dead (freed) strings.
    pub fn sweep_dead(&mut self, arena: &Arena<LuaString>) {
        self.retain(|r| arena.get(r).is_some());
    }

    /// Rehashes all entries into a new bucket array of the given size.
    fn rehash(&mut self, new_size: usize, arena: &Arena<LuaString>) {
        let mut new_slots = vec![StringSlot::EMPTY; new_size * 2];
        for &slot in &self.slots {
            let Some(r) = slot.entry else {
                continue;
            };
            if arena.get(r).is_some() {
                Self::insert_slot(&mut new_slots, slot);
            }
        }
        self.slots = new_slots;
        self.bucket_count = new_size;
    }
}

impl Default for StringTable {
    fn default() -> Self {
        Self::new()
    }
}

// ---------------------------------------------------------------------------
// Static intern cache (pointer-keyed fast path)
// ---------------------------------------------------------------------------

/// Identity hasher for `usize` pointer keys.
///
/// Pointer addresses are already well-distributed across bucket space;
/// rehashing them with SipHash would dominate the lookup cost we are
/// trying to avoid. `write_usize` stores the address directly; other
/// `write_*` calls are unused because the only key type is `usize`.
#[derive(Default)]
pub struct IdentityHasher(u64);

impl Hasher for IdentityHasher {
    #[inline]
    fn finish(&self) -> u64 {
        self.0
    }

    #[inline]
    fn write(&mut self, _bytes: &[u8]) {
        // Only `write_usize` is exercised for `HashMap<usize, _>` keys.
    }

    #[inline]
    fn write_usize(&mut self, n: usize) {
        self.0 = n as u64;
    }

    #[inline]
    fn write_u32(&mut self, n: u32) {
        self.0 = self.0.rotate_left(32) ^ u64::from(n);
    }
}

/// Pointer-keyed cache mapping a `&'static [u8]` address to its interned
/// `GcRef<LuaString>`. Entries are GC roots: they are marked during the
/// mark phase and never swept.
pub type StaticInternCache = HashMap<usize, GcRef<LuaString>, BuildHasherDefault<IdentityHasher>>;

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    // -- lua_hash tests --

    #[test]
    fn hash_empty_string() {
        // Empty string: h = 0 (length), loop never runs (0 < step=1 is false).
        assert_eq!(lua_hash(b""), 0);
    }

    #[test]
    fn hash_single_char() {
        // len=1, h=1, step=1, l1=1: h = 1 ^ ((1<<5) + (1>>2) + 'a')
        // = 1 ^ (32 + 0 + 97) = 1 ^ 129 = 128
        assert_eq!(lua_hash(b"a"), 128);
    }

    #[test]
    fn hash_deterministic() {
        let h1 = lua_hash(b"hello");
        let h2 = lua_hash(b"hello");
        assert_eq!(h1, h2);
    }

    #[test]
    fn hash_different_strings_differ() {
        // Different content should (almost certainly) produce different hashes.
        assert_ne!(lua_hash(b"hello"), lua_hash(b"world"));
        assert_ne!(lua_hash(b"a"), lua_hash(b"b"));
    }

    #[test]
    fn hash_short_strings_sample_all() {
        // For len <= 31, step = 1, so all characters are hashed.
        // Changing any byte should change the hash.
        let h1 = lua_hash(b"abc");
        let h2 = lua_hash(b"aXc");
        assert_ne!(h1, h2);
    }

    #[test]
    fn hash_long_string_samples() {
        // For a 64-byte string, step = (64 >> 5) + 1 = 3.
        // Only ~21 characters are sampled, not all 64.
        let mut data = vec![b'a'; 64];
        let h1 = lua_hash(&data);

        // Change a byte at a position that is NOT sampled.
        // Sampled positions walk backward from 63 with step 3:
        // 63, 60, 57, 54, 51, 48, 45, 42, 39, 36, 33, 30, 27, 24,
        // 21, 18, 15, 12, 9, 6, 3, 0.
        // Position 1 is NOT in that list.
        data[1] = b'Z';
        let h2 = lua_hash(&data);
        assert_eq!(h1, h2, "unsampled position should not affect hash");

        // Change a byte at a position that IS sampled (position 63).
        data[1] = b'a'; // reset
        data[63] = b'Z';
        let h3 = lua_hash(&data);
        assert_ne!(h1, h3, "sampled position should affect hash");
    }

    #[test]
    fn hash_embedded_null() {
        // Lua strings may contain embedded nulls.
        let h1 = lua_hash(b"ab\0cd");
        let h2 = lua_hash(b"ab\0ce");
        assert_ne!(h1, h2);
    }

    // -- LuaString tests --

    #[test]
    fn lua_string_accessors() {
        let s = LuaString::new(b"hello", lua_hash(b"hello"));
        assert_eq!(s.data(), b"hello");
        assert_eq!(s.len(), 5);
        assert!(!s.is_empty());
        assert_eq!(s.as_str(), Some("hello"));
        assert_eq!(s.hash(), lua_hash(b"hello"));
    }

    #[test]
    fn lua_string_empty() {
        let s = LuaString::new(b"", lua_hash(b""));
        assert!(s.is_empty());
        assert_eq!(s.len(), 0);
        assert_eq!(s.data(), b"");
    }

    #[test]
    fn lua_string_non_utf8() {
        let data = &[0xFF, 0xFE, 0x00, 0x80];
        let s = LuaString::new(data, lua_hash(data));
        assert_eq!(s.as_str(), None);
        assert_eq!(s.data(), data);
    }

    #[test]
    fn lua_string_equality() {
        let s1 = LuaString::new(b"hello", lua_hash(b"hello"));
        let s2 = LuaString::new(b"hello", lua_hash(b"hello"));
        let s3 = LuaString::new(b"world", lua_hash(b"world"));
        assert_eq!(s1, s2);
        assert_ne!(s1, s3);
    }

    #[test]
    fn lua_string_debug() {
        let s = LuaString::new(b"test", lua_hash(b"test"));
        let debug = format!("{s:?}");
        assert!(debug.contains("test"));
    }

    #[test]
    fn lua_string_display() {
        let s = LuaString::new(b"hello world", lua_hash(b"hello world"));
        assert_eq!(format!("{s}"), "hello world");
    }

    #[test]
    fn lua_string_trace_is_noop() {
        let s = LuaString::new(b"test", lua_hash(b"test"));
        assert!(!s.needs_trace());
        s.trace(); // no-op, should not panic
    }

    // -- StringTable tests --

    #[test]
    fn intern_creates_string() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let r = table.intern(b"hello", &mut arena, Color::White0);
        let Some(s) = arena.get(r) else {
            unreachable!("arena lookup should succeed");
        };
        assert_eq!(s.data(), b"hello");
        assert_eq!(s.hash(), lua_hash(b"hello"));
        assert_eq!(table.count(), 1);
    }

    #[test]
    fn intern_deduplicates() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let r1 = table.intern(b"hello", &mut arena, Color::White0);
        let r2 = table.intern(b"hello", &mut arena, Color::White0);
        assert_eq!(r1, r2, "same content should return same GcRef");
        assert_eq!(table.count(), 1, "should not allocate twice");
        assert_eq!(arena.len(), 1);
    }

    #[test]
    fn intern_hashed_deduplicates() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let hash = lua_hash(b"hello");

        let r1 = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);
        let r2 = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);

        assert_eq!(r1, r2, "same content should return same GcRef");
        assert_eq!(table.count(), 1, "should not allocate twice");
        assert_eq!(arena.len(), 1);
    }

    #[test]
    fn reinterning_a_dead_string_survives_the_string_sweep() {
        // Long strings skip the short cache, so re-interning reaches the
        // main table entry carrying the dead white after the atomic flip.
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let content = b"reused-string-longer-than-short-cache-limit";
        let hash = lua_hash(content);
        let dead = table.intern_hashed(content, hash, &mut arena, Color::White0);

        let revived = table.intern_hashed(content, hash, &mut arena, Color::White1);
        assert_eq!(revived, dead);
        assert_eq!(arena.color(revived), Some(Color::White1));

        let (freed, _, done) = arena.sweep_partial(Color::White0, Color::White1, 0, 64);
        assert!(done);
        assert_eq!(freed, 0, "a re-interned string must not be swept");
        assert_eq!(arena.get(revived).expect("string survives").data(), content);
    }

    #[test]
    fn reinterning_owned_bytes_revives_a_dead_string() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let content = b"owned-bytes-longer-than-short-cache-limit".to_vec();
        let hash = lua_hash(&content);
        let dead = table.intern_hashed_owned(content.clone(), hash, &mut arena, Color::White0);

        let revived = table.intern_hashed_owned(content, hash, &mut arena, Color::White1);
        assert_eq!(revived, dead);

        let (freed, _, _) = arena.sweep_partial(Color::White0, Color::White1, 0, 64);
        assert_eq!(freed, 0);
        assert!(arena.get(revived).is_some());
    }

    #[test]
    fn substring_cache_revalidates_after_white_flip() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let source_bytes = b"abcdefghijklmnopqrstuvwxyz";
        let source = table.intern(source_bytes, &mut arena, Color::White0);
        let cached = table
            .intern_subslice(source, 0, 10, &mut arena, Color::White0)
            .expect("substring cached");

        table.on_white_flip();
        let source = table.intern(source_bytes, &mut arena, Color::White1);
        let revived = table
            .intern_subslice(source, 0, 10, &mut arena, Color::White1)
            .expect("substring revived");
        assert_eq!(revived, cached);
        assert_eq!(arena.color(revived), Some(Color::White1));
        let (freed, _, _) = arena.sweep_partial(Color::White0, Color::White1, 0, 64);
        assert_eq!(freed, 0);
        assert_eq!(
            arena.get(revived).expect("substring survives").data(),
            b"abcdefghij"
        );
    }

    #[test]
    fn short_cache_revalidates_after_white_flip() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let hash = lua_hash(b"reused");
        let cached = table.intern_hashed(b"reused", hash, &mut arena, Color::White0);

        table.on_white_flip();
        let rehitted = table.intern_hashed(b"reused", hash, &mut arena, Color::White1);
        assert_eq!(rehitted, cached);
        assert_eq!(arena.color(rehitted), Some(Color::White1));
        let (freed, _, _) = arena.sweep_partial(Color::White0, Color::White1, 0, 64);
        assert_eq!(freed, 0);
        assert_eq!(
            arena.get(rehitted).expect("revived string survives").data(),
            b"reused"
        );
    }

    #[test]
    fn unreferenced_dead_string_is_still_swept() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let dead = table.intern(b"garbage", &mut arena, Color::White0);

        let (freed, _, _) = arena.sweep_partial(Color::White0, Color::White1, 0, 64);
        assert_eq!(freed, 1);
        assert!(arena.get(dead).is_none());
    }

    #[test]
    fn intern_hashed_owned_deduplicates() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let hash = lua_hash(b"hello");

        let r1 = table.intern_hashed_owned(b"hello".to_vec(), hash, &mut arena, Color::White0);
        let r2 = table.intern_hashed_owned(b"hello".to_vec(), hash, &mut arena, Color::White0);

        assert_eq!(r1, r2, "same content should return same GcRef");
        assert_eq!(table.count(), 1, "should not allocate twice");
        assert_eq!(arena.len(), 1);
        assert_eq!(
            arena.get(r1).expect("interned string should exist").data(),
            b"hello"
        );
    }

    #[test]
    fn intern_different_strings() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let r1 = table.intern(b"hello", &mut arena, Color::White0);
        let r2 = table.intern(b"world", &mut arena, Color::White0);
        assert_ne!(r1, r2);
        assert_eq!(table.count(), 2);
        assert_eq!(arena.len(), 2);
    }

    #[test]
    fn intern_empty_string() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let r = table.intern(b"", &mut arena, Color::White0);
        let Some(s) = arena.get(r) else {
            unreachable!("arena lookup should succeed");
        };
        assert!(s.is_empty());
        assert_eq!(table.count(), 1);
    }

    #[test]
    fn intern_with_embedded_null() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let data = b"hello\0world";
        let r = table.intern(data, &mut arena, Color::White0);
        let Some(s) = arena.get(r) else {
            unreachable!("arena lookup should succeed");
        };
        assert_eq!(s.data(), data);
        assert_eq!(s.len(), 11);
    }

    #[test]
    fn intern_triggers_resize() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let initial_buckets = table.bucket_count();
        assert_eq!(initial_buckets, MIN_STR_TAB_SIZE);

        // Intern enough strings to trigger resize (count > bucket_count).
        for i in 0..=initial_buckets {
            let data = format!("string_{i}");
            table.intern(data.as_bytes(), &mut arena, Color::White0);
        }

        assert_eq!(table.count(), initial_buckets + 1);
        assert_eq!(
            table.bucket_count(),
            initial_buckets * 2,
            "should have doubled"
        );

        // Verify all strings are still findable after resize.
        for i in 0..=initial_buckets {
            let data = format!("string_{i}");
            let r = table.intern(data.as_bytes(), &mut arena, Color::White0);
            let Some(s) = arena.get(r) else {
                unreachable!("arena lookup should succeed");
            };
            assert_eq!(s.data(), data.as_bytes());
        }
        // Count should not have increased (all were found).
        assert_eq!(table.count(), initial_buckets + 1);
    }

    #[test]
    fn reserve_leaves_growth_slack() {
        let arena = Arena::new();
        let mut table = StringTable::new();
        let initial_buckets = table.bucket_count();

        table.reserve(initial_buckets + 1, &arena);

        assert_eq!(
            table.bucket_count(),
            initial_buckets * 4,
            "reserve should avoid immediately rehashing again after a near-capacity hint"
        );
    }

    #[test]
    fn remove_free_and_reintern_allocates_a_live_short_string() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let hash = lua_hash(b"hello");

        let removed = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);
        table.remove(removed, &arena);
        arena.free(removed).expect("string freed");

        let fresh = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);
        assert_ne!(fresh, removed, "freed handle must not be returned");
        assert_eq!(
            arena.get(fresh).expect("fresh handle is live").data(),
            b"hello"
        );
        assert_eq!(table.count(), 1);
    }

    #[test]
    fn retain_rejects_live_short_entry_and_intern_allocates_fresh() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let hash = lua_hash(b"hello");

        let old = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);
        table.retain(|_| false);
        let fresh = table.intern_hashed(b"hello", hash, &mut arena, Color::White0);

        assert_ne!(fresh, old, "retain-rejected handle must stay rejected");
        assert_eq!(table.count(), 1);
        assert_eq!(
            arena.get(fresh).expect("fresh short string is live").data(),
            b"hello"
        );
    }

    #[test]
    fn remove_free_and_reintern_allocates_a_live_substring() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let source_bytes = b"abcdefghijklmnopqrstuvwxyz";
        let source = table.intern(source_bytes, &mut arena, Color::White0);

        let removed = table
            .intern_subslice(source, 0, 10, &mut arena, Color::White0)
            .expect("substring cached");
        table.remove(removed, &arena);
        arena.free(removed).expect("substring freed");

        let fresh = table
            .intern_subslice(source, 0, 10, &mut arena, Color::White0)
            .expect("substring re-interned");
        assert_ne!(fresh, removed, "freed substring must not be returned");
        assert_eq!(
            arena.get(fresh).expect("fresh substring is live").data(),
            b"abcdefghij"
        );
    }

    #[test]
    fn gc_stress_reinterning_after_remove_and_white_flips_stays_live() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let content = b"gc-stress-reusable-short";
        let hash = lua_hash(content);
        let mut current_white = Color::White0;

        for round in 0..64 {
            let live = table.intern_hashed(content, hash, &mut arena, current_white);
            assert!(arena.get(live).is_some());
            let previous_white = current_white;
            current_white = current_white.other_white();
            table.on_white_flip();
            let revived = table.intern_hashed(content, hash, &mut arena, current_white);
            assert_eq!(revived, live);
            let (freed, _, done) = arena.sweep_partial(previous_white, current_white, 0, u32::MAX);
            assert!(done);
            assert_eq!(freed, 0, "cached live string must survive sweep");
            if round % 3 == 0 {
                table.remove(revived, &arena);
                arena.free(revived).expect("live string freed");
                let fresh = table.intern_hashed(content, hash, &mut arena, current_white);
                assert_ne!(fresh, revived);
                assert_eq!(arena.get(fresh).expect("fresh string live").data(), content);
            }
        }
    }

    #[test]
    fn remove_decrements_count() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let r1 = table.intern(b"hello", &mut arena, Color::White0);
        let r2 = table.intern(b"world", &mut arena, Color::White0);
        assert_eq!(table.count(), 2);

        table.remove(r1, &arena);
        assert_eq!(table.count(), 1);

        // r2 should still be findable.
        let r2_again = table.intern(b"world", &mut arena, Color::White0);
        assert_eq!(r2, r2_again);
        assert_eq!(table.count(), 1);
    }

    #[test]
    fn maybe_shrink_below_threshold() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        // Grow the table first.
        let mut refs = Vec::new();
        for i in 0..65 {
            let data = format!("s{i}");
            refs.push(table.intern(data.as_bytes(), &mut arena, Color::White0));
        }
        // Should have grown past 64 buckets.
        assert!(table.bucket_count() > MIN_STR_TAB_SIZE * 2);
        let large_bucket_count = table.bucket_count();

        // Remove most strings to drop below 25% load.
        for &r in &refs[..60] {
            table.remove(r, &arena);
        }
        assert_eq!(table.count(), 5);

        table.maybe_shrink(&arena);
        assert!(
            table.bucket_count() < large_bucket_count,
            "should have shrunk"
        );

        // Remaining strings should still be findable.
        for &r in &refs[60..] {
            assert!(arena.get(r).is_some());
        }
    }

    #[test]
    fn no_shrink_below_minimum() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        // Intern and remove a single string.
        let r = table.intern(b"x", &mut arena, Color::White0);
        table.remove(r, &arena);
        assert_eq!(table.count(), 0);

        // Should not shrink below MINSTRTABSIZE.
        table.maybe_shrink(&arena);
        assert_eq!(table.bucket_count(), MIN_STR_TAB_SIZE);
    }

    #[test]
    fn string_table_default() {
        let table = StringTable::default();
        assert_eq!(table.count(), 0);
        assert_eq!(table.bucket_count(), MIN_STR_TAB_SIZE);
    }

    #[test]
    fn interning_preserves_identity_across_types() {
        // Verify that interning the same content from different sources
        // always returns the same GcRef.
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        let from_literal = table.intern(b"test", &mut arena, Color::White0);
        let from_string = table.intern(b"test", &mut arena, Color::White0);
        let from_vec = table.intern(b"test".as_ref(), &mut arena, Color::White0);

        assert_eq!(from_literal, from_string);
        assert_eq!(from_string, from_vec);
    }

    // -- IdentityHasher tests --

    #[test]
    fn identity_hasher_returns_written_usize() {
        use std::hash::Hasher;
        let mut h = IdentityHasher::default();
        h.write_usize(0xDEAD_BEEF);
        assert_eq!(h.finish(), 0xDEAD_BEEF);
    }

    #[test]
    fn identity_hasher_ignores_byte_writes() {
        use std::hash::Hasher;
        let mut h = IdentityHasher::default();
        h.write(&[1, 2, 3, 4]);
        assert_eq!(h.finish(), 0, "write() should be a no-op");
    }

    #[test]
    fn static_intern_cache_stores_ref() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();
        let mut cache = StaticInternCache::default();

        const KEY: &[u8] = b"static_literal";
        let key_ptr = KEY.as_ptr() as usize;

        // First insert — simulate what intern_string_static does.
        let r = table.intern(KEY, &mut arena, Color::White0);
        cache.insert(key_ptr, r);

        // Second lookup hits cache.
        assert_eq!(cache.get(&key_ptr).copied(), Some(r));
    }

    #[test]
    fn stress_many_strings() {
        let mut arena = Arena::new();
        let mut table = StringTable::new();

        // Intern 1000 unique strings.
        let mut refs = Vec::new();
        for i in 0..1000 {
            let data = format!("key_{i:04}");
            refs.push(table.intern(data.as_bytes(), &mut arena, Color::White0));
        }
        assert_eq!(table.count(), 1000);
        assert_eq!(arena.len(), 1000);

        // Verify all are still retrievable and deduplicated.
        for (i, &expected_ref) in refs.iter().enumerate() {
            let data = format!("key_{i:04}");
            let r = table.intern(data.as_bytes(), &mut arena, Color::White0);
            assert_eq!(r, expected_ref);
        }
        assert_eq!(table.count(), 1000);
    }
}
