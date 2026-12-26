//! Typed instructions in read-only storage. An image's key immediates are
//! string-table indices or immediate property indices. Each runtime binds
//! its own atom table. Child IDs and IC offsets already live in CodeUnit.

use alloc::{rc::Rc, sync::Arc, vec::Vec};
use core::ops::{Deref, DerefMut};

use super::{Insn, ValidateError, ValidateErrorKind};
use crate::{KeyKind, PropertyKey, StringId};

/// Storage for a unit's instructions when `static-code` is enabled. A slice
/// borrow sees the stored bits, including image-local keys. For operands in
/// the runtime's namespace, use [`super::CodeUnit::instructions`].
///
/// A mutable borrow on a cloned, unpublished unit copies the instructions to
/// RAM; their keys stay image-local. Publication and execution request only
/// shared borrows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instructions(Storage);

#[derive(Clone, Debug, PartialEq, Eq)]
enum Storage {
    /// Keys are indices into [`super::CodeUnit::keys`].
    Owned(Arc<[Insn]>),
    /// Between format validation and installation, internal to the loader.
    Unlinked(&'static [Insn], usize),
    Borrowed(&'static [Insn], Rc<Vec<StringId>>),
    /// An edited copy of a borrowed slice, with the keys of the image.
    Edited(Arc<[Insn]>, Rc<Vec<StringId>>),
}

/// The names an image-local key indexes.
pub(super) enum ImageKeys<'a> {
    Count(usize),
    Atoms(&'a [StringId]),
}

/// Whether the image-local key of `insn` is an index or a string of `keys`.
pub(super) fn in_range(insn: Insn, keys: ImageKeys<'_>) -> bool {
    let strings = match keys {
        ImageKeys::Count(count) => count,
        ImageKeys::Atoms(atoms) => atoms.len(),
    };
    match insn.key().kind() {
        KeyKind::Index(_) => true,
        KeyKind::String(id) => (id.index() as usize) < strings,
        KeyKind::Symbol(_) => false,
    }
}

/// The key an image-local operand names in the runtime.
#[inline(never)]
pub(super) fn resolve(insn: Insn, keys: ImageKeys<'_>) -> PropertyKey {
    match (insn.key().kind(), keys) {
        (KeyKind::String(id), ImageKeys::Atoms(atoms)) => {
            PropertyKey::atom(atoms[id.index() as usize])
        }
        _ => insn.key(),
    }
}

impl Instructions {
    /// Borrow an immutable instruction slice. Every atom key in the code
    /// indexes `atoms`; immediate numeric keys retain their encoding.
    /// Like keys passed to the code builder, atoms must be live and belong
    /// to the publishing runtime. The caller keeps them alive until publish.
    /// Share a single table among all units of one image.
    pub fn from_static(
        code: &'static [Insn],
        atoms: Rc<Vec<StringId>>,
    ) -> Result<Self, ValidateError> {
        let mut instructions = Self::unlinked(code, atoms.len())?;
        instructions.link(&atoms);
        Ok(instructions)
    }

    /// Verify every key before installation can allocate in a runtime.
    pub(crate) fn unlinked(code: &'static [Insn], strings: usize) -> Result<Self, ValidateError> {
        for (pc, insn) in code.iter().enumerate() {
            if insn.has_key() && !in_range(*insn, ImageKeys::Count(strings)) {
                return Err(ValidateError {
                    at: Some(pc as u32),
                    kind: ValidateErrorKind::ImageKey(insn.imm),
                });
            }
        }
        Ok(Self(Storage::Unlinked(code, strings)))
    }

    /// Bind exactly the table that was checked, without allocating again.
    pub(crate) fn link(&mut self, atoms: &Rc<Vec<StringId>>) {
        let Storage::Unlinked(code, strings) = self.0 else {
            unreachable!("only a verified, unlinked instruction slice can be bound");
        };
        assert_eq!(strings, atoms.len(), "one atom per image string");
        self.0 = Storage::Borrowed(code, Rc::clone(atoms));
    }

    /// The original, unmodified static slice, or `None` for owned code.
    pub fn borrowed(&self) -> Option<&'static [Insn]> {
        match self.0 {
            Storage::Owned(_) | Storage::Edited(..) => None,
            Storage::Unlinked(code, _) | Storage::Borrowed(code, _) => Some(code),
        }
    }

    /// The unit's own instructions, whose keys index its key table; `None`
    /// for a borrowed slice or a copy of one.
    pub(super) fn owned(&self) -> Option<&Arc<[Insn]>> {
        match &self.0 {
            Storage::Owned(code) => Some(code),
            _ => None,
        }
    }

    /// What image-local keys index; `None` for owned code.
    #[inline]
    pub(super) fn image_keys(&self) -> Option<ImageKeys<'_>> {
        match &self.0 {
            Storage::Owned(_) => None,
            Storage::Unlinked(_, strings) => Some(ImageKeys::Count(*strings)),
            Storage::Borrowed(_, atoms) | Storage::Edited(_, atoms) => {
                Some(ImageKeys::Atoms(atoms))
            }
        }
    }
}

impl From<Vec<Insn>> for Instructions {
    fn from(code: Vec<Insn>) -> Self {
        Self(Storage::Owned(code.into()))
    }
}

impl From<Arc<[Insn]>> for Instructions {
    fn from(code: Arc<[Insn]>) -> Self {
        Self(Storage::Owned(code))
    }
}

impl Deref for Instructions {
    type Target = [Insn];

    #[inline]
    fn deref(&self) -> &[Insn] {
        match &self.0 {
            Storage::Owned(code) | Storage::Edited(code, _) => code,
            Storage::Unlinked(code, _) | Storage::Borrowed(code, _) => code,
        }
    }
}

impl DerefMut for Instructions {
    fn deref_mut(&mut self) -> &mut [Insn] {
        if let Storage::Borrowed(code, atoms) = &self.0 {
            self.0 = Storage::Edited(Arc::from(*code), Rc::clone(atoms));
        }
        let (Storage::Owned(code) | Storage::Edited(code, _)) = &mut self.0 else {
            unreachable!("a mutable slice owns its instructions");
        };
        Arc::make_mut(code)
    }
}

impl<'a> IntoIterator for &'a Instructions {
    type Item = &'a Insn;
    type IntoIter = core::slice::Iter<'a, Insn>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl<'a> IntoIterator for &'a mut Instructions {
    type Item = &'a mut Insn;
    type IntoIter = core::slice::IterMut<'a, Insn>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter_mut()
    }
}
