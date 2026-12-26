// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! The session manager's two values of pending file operations
//! ([`pending_ops::VALUES`]) as the registry holds them, and the one way they
//! are written: only over what was read. For the MSI's actions, and for the
//! service host (`agents/roomlerd/src/win_service/boot_ops.rs`).

use std::ptr;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY, HKEY_LOCAL_MACHINE, REG_MULTI_SZ, REG_VALUE_TYPE, RegCloseKey, RegDeleteValueW,
    RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
};

use super::pending_ops;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// An open key, closed when it goes.
pub struct Key(HKEY);

impl Drop for Key {
    fn drop(&mut self) {
        // SAFETY: a key this module opened and nobody else closes.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The Session Manager key, open for `access`, or the Win32 code.
pub fn session_manager(access: u32) -> Result<Key, u32> {
    let path = wide(pending_ops::SESSION_MANAGER);
    let mut open: HKEY = ptr::null_mut();
    // SAFETY: an open of an existing key, closed by its guard.
    match unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, access, &mut open) } {
        ERROR_SUCCESS => Ok(Key(open)),
        rc => Err(rc),
    }
}

/// A value as it is stored, with no repair of its nulls (`RegGetValueW` adds
/// a missing one, so it is not used here).
#[derive(Debug, PartialEq, Eq)]
pub enum Stored {
    Absent,
    /// Not a `REG_MULTI_SZ`, or an odd number of bytes: never touched.
    Foreign(String),
    Units(Vec<u16>),
}

pub fn read(key: &Key, value: &str) -> Result<Stored, u32> {
    let name = wide(value);
    // SAFETY: the sizing call (null buffer), then a buffer of the size it
    // answered; a value that grew in between answers ERROR_MORE_DATA and is
    // asked again.
    unsafe {
        for _ in 0..3 {
            let (mut kind, mut bytes): (REG_VALUE_TYPE, u32) = (0, 0);
            let rc = RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut kind,
                ptr::null_mut(),
                &mut bytes,
            );
            if rc == ERROR_FILE_NOT_FOUND {
                return Ok(Stored::Absent);
            }
            if rc != ERROR_SUCCESS {
                return Err(rc);
            }
            let mut buf = vec![0u8; bytes as usize];
            let rc = RegQueryValueExW(
                key.0,
                name.as_ptr(),
                ptr::null(),
                &mut kind,
                buf.as_mut_ptr(),
                &mut bytes,
            );
            match rc {
                ERROR_SUCCESS => {}
                ERROR_MORE_DATA => continue,
                ERROR_FILE_NOT_FOUND => return Ok(Stored::Absent),
                other => return Err(other),
            }
            buf.truncate(bytes as usize);
            if kind != REG_MULTI_SZ {
                return Ok(Stored::Foreign(format!("it is of type {kind}")));
            }
            if !buf.len().is_multiple_of(2) {
                return Ok(Stored::Foreign(format!(
                    "it holds an odd {} bytes",
                    buf.len()
                )));
            }
            return Ok(Stored::Units(
                buf.chunks_exact(2)
                    .map(|b| u16::from_le_bytes([b[0], b[1]]))
                    .collect(),
            ));
        }
    }
    Err(ERROR_MORE_DATA)
}

/// Both lists as they are now, in the order of [`pending_ops::VALUES`]: nothing for a
/// value that is not there, and `Err` with the reason where one cannot be read. For
/// whoever has to know all that waits.
pub fn both(key: &Key) -> Result<[Vec<u16>; 2], String> {
    let list = |value: &str| match read(key, value) {
        Ok(Stored::Units(units)) => Ok(units),
        Ok(Stored::Absent) => Ok(Vec::new()),
        Ok(Stored::Foreign(why)) => Err(format!("{value}: {why}")),
        Err(rc) => Err(format!("reading {value} failed (error {rc})")),
    };
    let [first, second] = pending_ops::VALUES;
    Ok([list(first)?, list(second)?])
}

/// Write a value back, or delete it when no operation is left.
fn write(key: &Key, value: &str, units: &[u16]) -> u32 {
    let name = wide(value);
    // SAFETY: `units` is a complete REG_MULTI_SZ, passed with its byte length.
    unsafe {
        if units.is_empty() {
            RegDeleteValueW(key.0, name.as_ptr())
        } else {
            RegSetValueExW(
                key.0,
                name.as_ptr(),
                0,
                REG_MULTI_SZ,
                units.as_ptr().cast(),
                (units.len() * 2) as u32,
            )
        }
    }
}

/// What is done to one value: the lines that say it, and the value to write over
/// it, as [`pending_ops::Plan::rewritten`].
pub struct Change {
    pub said: Vec<String>,
    pub left: usize,
    pub rewritten: Option<Vec<u16>>,
}

/// What a line that [`rewrite`] says is about, for a log that has levels.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Line {
    /// What was done to an operation, or that a value could not be read or written.
    Event,
    /// How a value stands, where nothing is amiss.
    State,
}

/// Plan one value and write it back, and `say` so. `nothing` is what is said of
/// a value that stays as it is.
pub fn rewrite(
    key: &Key,
    value: &str,
    nothing: &str,
    say: &mut dyn FnMut(Line, String),
    plan: impl Fn(&[u16]) -> Result<Change, pending_ops::Malformed>,
) {
    // Another program may add an operation at any time: the value is written
    // only over what was read, and otherwise read and planned again.
    for _ in 0..3 {
        let stored = match read(key, value) {
            Ok(Stored::Units(units)) => units,
            Ok(Stored::Absent) => return say(Line::State, format!("{value} is not set")),
            Ok(Stored::Foreign(why)) => {
                return say(Line::Event, format!("{value} is left as it is: {why}"));
            }
            Err(rc) => {
                return say(
                    Line::Event,
                    format!("reading {value} failed (error {rc}); it is left as it is"),
                );
            }
        };
        let change = match plan(&stored) {
            Ok(change) => change,
            Err(why) => return say(Line::Event, format!("{value} is left as it is: {why}")),
        };
        let Some(rewritten) = change.rewritten else {
            change.said.into_iter().for_each(|s| say(Line::Event, s));
            return say(
                Line::State,
                format!("{value} {nothing} ({} operations)", change.left),
            );
        };
        match read(key, value) {
            Ok(Stored::Units(now)) if now == stored => {}
            _ => continue,
        }
        let rc = write(key, value, &rewritten);
        if rc != ERROR_SUCCESS {
            return say(
                Line::Event,
                format!("writing {value} failed (error {rc}); it stays as it was"),
            );
        }
        change.said.into_iter().for_each(|s| say(Line::Event, s));
        let left = if rewritten.is_empty() {
            format!("{value} deleted: no operation was left")
        } else {
            format!(
                "{value} keeps its other {} operations as they were",
                change.left
            )
        };
        return say(Line::State, left);
    }
    say(
        Line::Event,
        format!("{value} changed while it was read, three times; it stays as it is"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RegCreateKeyW, RegDeleteKeyW,
    };

    /// A key of this test's own below HKCU, gone with the guard. Never the
    /// Session Manager's.
    struct Throwaway(String, Key);

    impl Throwaway {
        fn new(name: &str) -> Self {
            let path = format!(r"Software\roomler-test-{}-{name}", std::process::id());
            let (at, mut open) = (wide(&path), ptr::null_mut());
            // SAFETY: a key made for this test, closed by its guard.
            let rc = unsafe { RegCreateKeyW(HKEY_CURRENT_USER, at.as_ptr(), &mut open) };
            assert_eq!(rc, ERROR_SUCCESS);
            Self(path, Key(open))
        }
    }

    impl Drop for Throwaway {
        fn drop(&mut self) {
            let at = wide(&self.0);
            // SAFETY: the key this test made.
            unsafe { RegDeleteKeyW(HKEY_CURRENT_USER, at.as_ptr()) };
        }
    }

    fn units(text: &str) -> Vec<u16> {
        text.replace('|', "\0").encode_utf16().collect()
    }

    const VALUE: &str = pending_ops::VALUES[0];

    fn to(rewritten: Option<Vec<u16>>) -> Result<Change, pending_ops::Malformed> {
        Ok(Change {
            said: vec!["planned".to_string()],
            left: 1,
            rewritten,
        })
    }

    /// Raw both ways, empty strings and all, and a value left with nothing is gone.
    #[test]
    fn a_value_is_written_as_it_was_planned() {
        let key = Throwaway::new("written");
        assert_eq!(read(&key.1, VALUE), Ok(Stored::Absent));
        let before = units(r"\??\C:\a||\??\C:\b|\??\C:\c||");
        assert_eq!(write(&key.1, VALUE, &before), ERROR_SUCCESS);
        assert_eq!(read(&key.1, VALUE), Ok(Stored::Units(before.clone())));
        let mut said = Vec::new();
        let after = units(r"\??\C:\b|\??\C:\c||");
        rewrite(&key.1, VALUE, "", &mut |l, s| said.push((l, s)), |stored| {
            assert_eq!(stored, before);
            to(Some(after.clone()))
        });
        assert_eq!(read(&key.1, VALUE), Ok(Stored::Units(after)));
        assert_eq!(said[0], (Line::Event, "planned".to_string()));
        rewrite(&key.1, VALUE, "", &mut |l, s| said.push((l, s)), |_| {
            to(Some(Vec::new()))
        });
        assert_eq!(read(&key.1, VALUE), Ok(Stored::Absent));
        assert!(said[3].1.contains("deleted"), "{said:?}");
        // A value that is not there, and one with nothing to do: said, and nothing
        // is amiss. So is what a write leaves; what it took out is not (above).
        rewrite(&key.1, VALUE, "", &mut |l, s| said.push((l, s)), |_| {
            panic!("there is nothing to plan")
        });
        write(&key.1, VALUE, &before);
        rewrite(
            &key.1,
            VALUE,
            "holds none",
            &mut |l, s| said.push((l, s)),
            |_| {
                Ok(Change {
                    said: Vec::new(),
                    left: 2,
                    rewritten: None,
                })
            },
        );
        for (at, what) in [
            (1, "keeps its other 1"),
            (3, "deleted"),
            (4, "is not set"),
            (5, "holds none (2 operations)"),
        ] {
            assert_eq!(said[at].0, Line::State, "{said:?}");
            assert!(said[at].1.contains(what), "{said:?}");
        }
        assert_eq!(said.len(), 6);
        // One that is not to be read is.
        let mut said = Vec::new();
        write(&key.1, VALUE, &units("odd|"));
        rewrite(&key.1, VALUE, "", &mut |l, s| said.push((l, s)), |stored| {
            pending_ops::operations(stored).map(|_| panic!("it is malformed"))
        });
        assert_eq!(said.len(), 1);
        assert_eq!(said[0].0, Line::Event, "{said:?}");
    }

    /// #5216 — each list in its place: what waits in the second alone is seen, and a list
    /// that is no list is an answer about neither.
    #[test]
    fn both_lists_are_read_or_the_reason_is_said() {
        let key = Throwaway::new("both");
        let [first, second] = pending_ops::VALUES;
        assert_eq!(both(&key.1), Ok([Vec::new(), Vec::new()]));
        let ours = units(r"\??\C:\ours|||");
        write(&key.1, second, &ours);
        assert_eq!(both(&key.1), Ok([Vec::new(), ours.clone()]));
        let theirs = units(r"\??\C:\theirs|\??\C:\onto||");
        write(&key.1, first, &theirs);
        assert_eq!(both(&key.1), Ok([theirs.clone(), ours]));
        for value in [second, first] {
            let (name, text) = (wide(value), wide("text"));
            // SAFETY: a value of this test's own key, with its length in bytes.
            let rc = unsafe {
                RegSetValueExW(
                    key.1.0,
                    name.as_ptr(),
                    0,
                    REG_SZ,
                    text.as_ptr().cast(),
                    (text.len() * 2) as u32,
                )
            };
            assert_eq!(rc, ERROR_SUCCESS);
            assert_eq!(both(&key.1), Err(format!("{value}: it is of type 1")));
            write(&key.1, value, &theirs);
        }
    }

    /// Another program adds an operation between the read and the write: the plan
    /// is made again on what is there now, and one that keeps changing is left.
    #[test]
    fn what_another_program_adds_meanwhile_is_never_lost() {
        let key = Throwaway::new("meanwhile");
        write(&key.1, VALUE, &units(r"\??\C:\a|||"));
        let theirs = units(r"\??\C:\a||\??\C:\theirs|||");
        let rounds = RefCell::new(0);
        rewrite(&key.1, VALUE, "", &mut |_, _| {}, |stored| {
            *rounds.borrow_mut() += 1;
            if *rounds.borrow() == 1 {
                write(&key.1, VALUE, &theirs);
                return to(Some(Vec::new()));
            }
            assert_eq!(stored, theirs, "planned again on what is there now");
            to(Some(units(r"\??\C:\theirs|||")))
        });
        assert_eq!(*rounds.borrow(), 2);
        assert_eq!(
            read(&key.1, VALUE),
            Ok(Stored::Units(units(r"\??\C:\theirs|||")))
        );

        let mut said = Vec::new();
        rewrite(&key.1, VALUE, "", &mut |l, s| said.push((l, s)), |stored| {
            let more = [&stored[..stored.len() - 1], &units(r"\??\C:\more|||")[..]].concat();
            write(&key.1, VALUE, &more);
            to(Some(Vec::new()))
        });
        assert_eq!(said[0].0, Line::Event);
        assert!(said[0].1.contains("three times"), "{said:?}");
        let Ok(Stored::Units(left)) = read(&key.1, VALUE) else {
            panic!("the value is gone");
        };
        assert_eq!(pending_ops::operations(&left).unwrap().len(), 4);
    }
}
