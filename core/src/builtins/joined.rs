//! A string result built as bytes while every unit fits in one, else as
//! UTF-16: a Latin-1 result is never widened and narrowed again, and a
//! widened one holds a unit past Latin-1, so it is canonical UTF-16 with no
//! narrowing scan. A text whose length is not known beforehand is held to the
//! string limit and the heap cap while it grows ([`Growth`]).

use crate::heap::string::StringRepr;
use crate::value::{StringId, Value};
use crate::vm::error;
use crate::vm::{Cx, Throw};
use alloc::vec::Vec;

/// Every look at the cap may collect, so a caller roots what it uses
/// afterwards first. The stress mode looks each time, not only at the sizes
/// below, and so checks every caller.
const STRESS: bool = cfg!(feature = "gc-stress");

/// Runs `build`, which counts its texts to the heap cap as they grow
/// ([`Growth`]); however it ends, they count no longer.
pub(crate) fn building<T>(
    cx: &mut Cx<'_>,
    build: impl FnOnce(&mut Cx<'_>) -> Result<T, Throw>,
) -> Result<T, Throw> {
    let held = cx.heap.held();
    let result = build(cx);
    cx.heap.release_to(held);
    result
}

/// Counts a list a built-in keeps in its own memory to the heap cap, as it
/// takes entry `index` of `bytes`: 1,024 entries at a time. Within
/// [`building`].
#[inline]
pub(crate) fn list_entry(cx: &mut Cx<'_>, index: usize, bytes: usize) -> Result<(), Throw> {
    const ENTRIES: usize = 1024;
    let entries = if STRESS {
        1
    } else if index % ENTRIES == ENTRIES - 1 {
        ENTRIES
    } else {
        return Ok(());
    };
    cx.heap
        .hold(entries * bytes)
        .map_err(|error| error::heap_error(cx, error))
}

/// Fails when a text of `bytes`, about to be built in one go, does not fit
/// under the heap cap.
pub(crate) fn fits(cx: &mut Cx<'_>, bytes: usize) -> Result<(), Throw> {
    if bytes < Growth::STEP && !STRESS {
        return Ok(());
    }
    building(cx, |cx| {
        cx.heap
            .hold(bytes)
            .map_err(|error| error::heap_error(cx, error))
    })
}

/// The text `build` makes within the units it is given, or `None` when it
/// would be longer: the string limit, or what the heap cap leaves (after a
/// collection, when that is too little at first).
pub(crate) fn within_bounds<T>(
    cx: &mut Cx<'_>,
    build: impl Fn(usize) -> Option<T>,
) -> Result<T, Throw> {
    if STRESS {
        fits(cx, 0)?;
    }
    let most = units_left(cx);
    match build(most) {
        Some(built) => Ok(built),
        None => within_bounds_again(cx, most, build),
    }
}

fn units_left(cx: &Cx<'_>) -> usize {
    (cx.heap.room_to_hold() / 2).min(super::string::MAX_STRING)
}

#[cold]
#[inline(never)]
fn within_bounds_again<T>(
    cx: &mut Cx<'_>,
    most: usize,
    build: impl Fn(usize) -> Option<T>,
) -> Result<T, Throw> {
    if most < super::string::MAX_STRING {
        cx.heap.collect();
        let most = units_left(cx);
        if let Some(built) = build(most) {
            return Ok(built);
        }
        if most < super::string::MAX_STRING {
            return Err(error::out_of_memory(cx));
        }
    }
    Err(error::string_too_long(cx))
}

/// The bounds of a [`Joined`] text while it grows: the string length limit
/// and the heap cap, both looked at when the text has grown by an eighth (at
/// least [`Growth::STEP`] units) since the last look. Within [`building`].
pub(crate) struct Growth {
    /// The length at which to look again.
    next: usize,
    /// The bytes counted to the heap cap so far.
    held: usize,
}

impl Growth {
    /// The most units a caller adds between two checks from one source, and
    /// the shortest text the cap is asked about.
    pub(crate) const STEP: usize = 1 << 14;

    pub(crate) const fn new() -> Self {
        Growth {
            next: Self::STEP,
            held: 0,
        }
    }

    /// Looks at the bounds when `text` has grown enough.
    #[inline(always)]
    pub(crate) fn check(&mut self, cx: &mut Cx<'_>, text: &Joined) -> Result<(), Throw> {
        if text.len() < self.next && !STRESS {
            return Ok(());
        }
        self.look(cx, text)
    }

    #[cold]
    #[inline(never)]
    fn look(&mut self, cx: &mut Cx<'_>, text: &Joined) -> Result<(), Throw> {
        let len = text.len();
        if len > super::string::MAX_STRING {
            return Err(error::string_too_long(cx));
        }
        let bytes = text.bytes();
        if bytes > self.held {
            cx.heap
                .hold(bytes - self.held)
                .map_err(|error| error::heap_error(cx, error))?;
            self.held = bytes;
        }
        self.next = (len + (len / 8).max(Self::STEP)).min(super::string::MAX_STRING + 1);
        Ok(())
    }

    /// The string of the complete `text`, which counts to the cap as a
    /// string from here on.
    pub(crate) fn finish(self, cx: &mut Cx<'_>, text: Joined) -> Result<Value, Throw> {
        let held = cx.heap.held().saturating_sub(self.held);
        cx.heap.release_to(held);
        text.finish(cx)
    }
}

pub(crate) enum Joined {
    Bytes(Vec<u8>),
    /// Holds at least one unit past `0xFF`.
    Units(Vec<u16>),
}

impl Joined {
    pub(crate) fn with_capacity(capacity: usize) -> Self {
        Joined::Bytes(Vec::with_capacity(capacity))
    }

    pub(crate) fn len(&self) -> usize {
        match self {
            Joined::Bytes(bytes) => bytes.len(),
            Joined::Units(units) => units.len(),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Joined::Bytes(bytes) => bytes.len(),
            Joined::Units(units) => units.len() * 2,
        }
    }

    fn widen(&mut self) -> &mut Vec<u16> {
        if let Joined::Bytes(bytes) = self {
            let mut units = Vec::with_capacity(bytes.capacity().max(bytes.len() * 2));
            units.extend(bytes.iter().map(|&byte| u16::from(byte)));
            *self = Joined::Units(units);
        }
        match self {
            Joined::Units(units) => units,
            Joined::Bytes(_) => unreachable!("widened above"),
        }
    }

    pub(crate) fn push_bytes(&mut self, part: &[u8]) {
        match self {
            Joined::Bytes(bytes) => bytes.extend_from_slice(part),
            Joined::Units(units) => units.extend(part.iter().map(|&byte| u16::from(byte))),
        }
    }

    #[inline]
    pub(crate) fn push_byte(&mut self, byte: u8) {
        match self {
            Joined::Bytes(bytes) => bytes.push(byte),
            Joined::Units(units) => units.push(u16::from(byte)),
        }
    }

    /// The units another builder holds.
    pub(crate) fn push_joined(&mut self, other: &Joined) {
        match other {
            Joined::Bytes(bytes) => self.push_bytes(bytes),
            Joined::Units(units) => self.widen().extend_from_slice(units),
        }
    }

    /// Drops the units past `len`; a widened builder left with no unit past
    /// `0xFF` is narrowed again, so it stays canonical. Returns the units it
    /// read for that.
    pub(crate) fn truncate(&mut self, len: usize) -> usize {
        match self {
            Joined::Bytes(bytes) => {
                bytes.truncate(len);
                0
            }
            Joined::Units(units) => {
                units.truncate(len);
                if let Some(wide) = units.iter().position(|&unit| unit > 0xFF) {
                    return wide;
                }
                *self = Joined::Bytes(units.iter().map(|&unit| unit as u8).collect());
                len
            }
        }
    }

    /// `count` copies of the Latin-1 unit `byte`.
    pub(crate) fn push_byte_run(&mut self, byte: u8, count: usize) {
        match self {
            Joined::Bytes(bytes) => bytes.resize(bytes.len() + count, byte),
            Joined::Units(units) => units.resize(units.len() + count, u16::from(byte)),
        }
    }

    pub(crate) fn push_units(&mut self, part: &[u16]) {
        if let Joined::Bytes(bytes) = self
            && part.iter().all(|&unit| unit <= 0xFF)
        {
            bytes.extend(part.iter().map(|&unit| unit as u8));
            return;
        }
        self.widen().extend_from_slice(part);
    }

    /// The units of `repr`, copied from where they lie.
    pub(crate) fn push_repr(&mut self, repr: &StringRepr) {
        match repr {
            StringRepr::OneByte(bytes) => self.push_bytes(bytes),
            // A canonical two-byte string holds a unit past `0xFF`.
            StringRepr::TwoByte(units) => self.widen().extend_from_slice(units),
        }
    }

    /// Units `range` of the string `id`, copied from where they lie.
    pub(crate) fn push_subject(
        &mut self,
        cx: &Cx<'_>,
        id: StringId,
        range: core::ops::Range<usize>,
    ) {
        match cx.heap.string(id).repr() {
            StringRepr::OneByte(bytes) => self.push_bytes(&bytes[range]),
            StringRepr::TwoByte(units) => self.push_units(&units[range]),
        }
    }

    pub(crate) fn push_string(&mut self, cx: &Cx<'_>, id: StringId) {
        self.push_repr(cx.heap.string(id).repr());
    }

    /// The string value, with no scan of its units; a result over the
    /// string limit is a `RangeError`.
    pub(crate) fn finish(self, cx: &mut Cx<'_>) -> Result<Value, Throw> {
        if self.len() > super::string::MAX_STRING {
            return Err(error::string_too_long(cx));
        }
        let repr = match self {
            Joined::Bytes(bytes) => StringRepr::OneByte(bytes.into()),
            Joined::Units(units) => StringRepr::TwoByte(units.into()),
        };
        super::string_repr(cx, repr)
    }
}
