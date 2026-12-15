// SPDX-License-Identifier: MIT OR Apache-2.0
// Copyright (c) Opinsys Oy 2025-2026

//! Owned `IOKit` handles and typed views into immutable property snapshots.

use anyhow::{Context, Result, ensure};
use std::{
    ffi::{CStr, c_char, c_void},
    ptr,
};

type Ref = *const c_void;
const SERVICE: &CStr = c"IOService";
const UTF8: u32 = 0x0800_0100;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> Ref;
    fn IOServiceGetMatchingServices(port: u32, matching: Ref, iter: *mut u32) -> i32;
    fn IOIteratorNext(iter: u32) -> u32;
    fn IOIteratorIsValid(iter: u32) -> i32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IOObjectConformsTo(object: u32, class: *const c_char) -> i32;
    fn IORegistryEntryGetRegistryEntryID(entry: u32, id: *mut u64) -> i32;
    fn IORegistryEntryGetParentIterator(entry: u32, plane: *const c_char, iter: *mut u32) -> i32;
    fn IORegistryEntryCreateCFProperties(
        entry: u32,
        props: *mut Ref,
        allocator: Ref,
        options: u32,
    ) -> i32;
    fn IORegistryEntryCopyPath(entry: u32, plane: *const c_char) -> Ref;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFRelease(value: Ref);
    fn CFGetTypeID(value: Ref) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: Ref, key: Ref) -> Ref;
    fn CFStringGetTypeID() -> usize;
    fn CFStringCreateWithCString(allocator: Ref, text: *const c_char, encoding: u32) -> Ref;
    fn CFStringGetCString(value: Ref, buf: *mut c_char, size: isize, encoding: u32) -> u8;
    fn CFStringGetLength(value: Ref) -> isize;
    fn CFNumberGetTypeID() -> usize;
    fn CFNumberGetValue(value: Ref, kind: isize, out: *mut c_void) -> u8;
    fn CFBooleanGetTypeID() -> usize;
    fn CFBooleanGetValue(value: Ref) -> u8;
}

fn check(status: i32) -> Result<()> {
    ensure!(status == 0, "IOKit error {status:#x}");
    Ok(())
}

pub(super) struct Entry(u32);

impl Drop for Entry {
    fn drop(&mut self) {
        unsafe { IOObjectRelease(self.0) };
    }
}

pub(super) struct Entries(Entry);

impl Entries {
    pub(super) fn media() -> Result<Self> {
        let mut iter = 0;
        // GetMatchingServices consumes the matching dictionary even on failure.
        unsafe {
            let matching = IOServiceMatching(c"IOMedia".as_ptr());
            ensure!(!matching.is_null(), "Cannot match IOMedia");
            check(IOServiceGetMatchingServices(0, matching, &raw mut iter))?;
        }
        Ok(Self(Entry(iter)))
    }

    pub(super) fn next(&self) -> Result<Option<Entry>> {
        let iter = self.0.0;
        let object = unsafe { IOIteratorNext(iter) };
        if object != 0 {
            return Ok(Some(Entry(object)));
        }
        ensure!(
            unsafe { IOIteratorIsValid(iter) } != 0,
            "Registry changed during enumeration"
        );
        Ok(None)
    }
}

impl Entry {
    pub(super) fn id(&self) -> Result<u64> {
        let mut id = 0;
        check(unsafe { IORegistryEntryGetRegistryEntryID(self.0, &raw mut id) })?;
        Ok(id)
    }

    pub(super) fn is(&self, class: &CStr) -> bool {
        unsafe { IOObjectConformsTo(self.0, class.as_ptr()) != 0 }
    }

    pub(super) fn parent(&self) -> Result<Self> {
        let mut iter = 0;
        check(unsafe {
            IORegistryEntryGetParentIterator(self.0, SERVICE.as_ptr(), &raw mut iter)
        })?;
        let parents = Entries(Self(iter));
        let parent = parents.next()?.context("Missing registry parent")?;
        ensure!(parents.next()?.is_none(), "Ambiguous registry parent");
        Ok(parent)
    }

    pub(super) fn path(&self) -> Result<String> {
        let path = Owned::new(unsafe { IORegistryEntryCopyPath(self.0, SERVICE.as_ptr()) })?;
        path.value().string()
    }

    pub(super) fn properties(&self) -> Result<Owned> {
        let mut dict = ptr::null();
        check(unsafe { IORegistryEntryCreateCFProperties(self.0, &raw mut dict, ptr::null(), 0) })?;
        Owned::new(dict)
    }
}

pub(super) struct Owned(Ref);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

impl Owned {
    fn new(value: Ref) -> Result<Self> {
        ensure!(!value.is_null(), "Missing Core Foundation object");
        Ok(Self(value))
    }

    pub(super) fn value(&self) -> Value<'_> {
        Value {
            owner: self,
            raw: self.0,
        }
    }
}

// Nested dictionary values are borrowed for the lifetime of the root copy.
#[derive(Clone, Copy)]
pub(super) struct Value<'a> {
    owner: &'a Owned,
    raw: Ref,
}

impl Value<'_> {
    fn require(self, kind: unsafe extern "C" fn() -> usize) -> Result<()> {
        ensure!(
            unsafe { CFGetTypeID(self.raw) == kind() },
            "Invalid registry property type"
        );
        Ok(())
    }

    pub(super) fn find(self, key: &CStr) -> Result<Option<Self>> {
        self.require(CFDictionaryGetTypeID)?;
        let key =
            Owned::new(unsafe { CFStringCreateWithCString(ptr::null(), key.as_ptr(), UTF8) })?;
        let raw = unsafe { CFDictionaryGetValue(self.raw, key.0) };
        Ok((!raw.is_null()).then_some(Self {
            owner: self.owner,
            raw,
        }))
    }

    pub(super) fn get(self, key: &CStr) -> Result<Self> {
        self.find(key)?
            .with_context(|| format!("Missing registry key {key:?}"))
    }

    pub(super) fn boolean(self) -> Result<bool> {
        self.require(CFBooleanGetTypeID)?;
        Ok(unsafe { CFBooleanGetValue(self.raw) != 0 })
    }

    pub(super) fn number(self) -> Result<u64> {
        self.require(CFNumberGetTypeID)?;
        let mut value = 0_i64;
        // kCFNumberSInt64Type = 4.
        ensure!(
            unsafe { CFNumberGetValue(self.raw, 4, (&raw mut value).cast()) } != 0,
            "Invalid registry integer"
        );
        Ok(value.try_into()?)
    }

    pub(super) fn string(self) -> Result<String> {
        self.require(CFStringGetTypeID)?;
        let mut buf = [0_u8; 4096];
        let len = isize::try_from(buf.len())?;
        ensure!(
            unsafe { CFStringGetCString(self.raw, buf.as_mut_ptr().cast(), len, UTF8) } != 0,
            "Invalid registry string"
        );
        let text = CStr::from_bytes_until_nul(&buf)?.to_str()?;
        ensure!(
            text.encode_utf16().count() == usize::try_from(unsafe { CFStringGetLength(self.raw) })?,
            "Embedded NUL in registry string"
        );
        Ok(text.to_owned())
    }
}
