//! Keyboard button prompts (ported from mandy's `leonida-hle/src/modules/glyphs.rs`, GPL-3.0, ProjectLeonida).
//!
//! The title has one set of button glyphs, an Xbox one: a Scaleform movie of vector sprites
//! (`platform_xbsx.input_icons`) that sits in `data.rpf` as one zlib stream. While the keyboard and mouse layout is
//! on (`VICTORY_KBM_PC`, see `gameinput::layout_on`), the title's read of that stream is answered with a movie that
//! draws keys instead (`pc_prompt_glyphs.gfx`, built by mandy's `tools/pc_prompt_glyphs.py` over the title's own).
//!
//! The read is recognised without the archive's table of contents: the title asks DirectStorage for a zlib request
//! on `data.rpf` at the stream's offset, with the inflated size it knows, so a request for that file at that offset
//! and that size is the movie. The replacement is served inflated; the archive is not touched. The title reads the
//! movie once, a few seconds after it starts.
//!
//! `VICTORY_PC_GLYPHS` names the movie file, or `off` (or `0`) to keep the title's own; without it the file is looked
//! for beside the runtime, in the six folders above it, then in the working folder.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// The archive the movie is in.
pub const ARCHIVE: &str = "data.rpf";
/// Where its zlib stream starts in the archive, and what it inflates to.
pub const MOVIE_OFFSET: u64 = 0x117d_7000;
pub const MOVIE_SIZE: u32 = 28_148;

const FILE: &str = "pc_prompt_glyphs.gfx";
const VARIABLE: &str = "VICTORY_PC_GLYPHS";

/// Whether a read of `file` at `offset` inflating to `size` bytes is the title's glyph movie.
pub fn is_movie(file: &str, offset: u64, size: u32) -> bool {
    offset == MOVIE_OFFSET && size == MOVIE_SIZE && {
        let name = file.rsplit(['\\', '/']).next().unwrap_or(file);
        name.eq_ignore_ascii_case(ARCHIVE)
    }
}

/// A movie that can stand in for the title's: Scaleform's or Flash's header (`GFX`/`FWS`, uncompressed) whose
/// length field is the whole file, as long as the one it replaces.
fn valid(movie: &[u8]) -> Result<(), String> {
    if movie.len() != MOVIE_SIZE as usize {
        return Err(format!("{} bytes, not {MOVIE_SIZE}", movie.len()));
    }
    if !(movie.starts_with(b"GFX") || movie.starts_with(b"FWS")) {
        return Err("not an uncompressed GFX movie".into());
    }
    let length = u32::from_le_bytes([movie[4], movie[5], movie[6], movie[7]]);
    if length != MOVIE_SIZE {
        return Err(format!("its header says {length} bytes"));
    }
    Ok(())
}

/// What the variable asks for.
#[derive(Debug, PartialEq, Eq)]
enum Source {
    /// `off` or `0`: the title's own movie stays.
    Off,
    /// This file.
    File(PathBuf),
    /// Not set: the file beside the runtime, or above it.
    Search,
}

fn source(value: Option<OsString>) -> Source {
    match value {
        Some(v) if v == "off" || v == "0" => Source::Off,
        Some(v) if !v.is_empty() => Source::File(PathBuf::from(v)),
        _ => Source::Search,
    }
}

/// Where the movie is looked for: beside the runtime and up to six folders above it, then the working folder.
fn candidates(file: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut at = exe.parent().map(Path::to_path_buf);
        for _ in 0..7 {
            let Some(dir) = at else { break };
            found.push(dir.join(file));
            at = dir.parent().map(Path::to_path_buf);
        }
    }
    found.push(PathBuf::from(file));
    found
}

/// Reads and checks one movie file.
fn read(path: &Path) -> Result<Vec<u8>, String> {
    let movie = std::fs::read(path).map_err(|error| format!("cannot be read: {error}"))?;
    valid(&movie).map(|()| movie)
}

fn load() -> Option<Vec<u8>> {
    let path = match source(std::env::var_os(VARIABLE)) {
        Source::Off => {
            tracing::info!("prompt glyphs: {VARIABLE}=off, the title's own glyphs stay");
            return None;
        }
        Source::File(path) => path,
        Source::Search => match candidates(FILE).into_iter().find(|p| p.is_file()) {
            Some(path) => path,
            None => {
                tracing::warn!("prompt glyphs: {FILE} not found beside the runtime; the title's Xbox glyphs stay");
                return None;
            }
        },
    };
    match read(&path) {
        Ok(movie) => {
            tracing::info!(path = %path.display(), "prompt glyphs: keyboard movie loaded");
            Some(movie)
        }
        Err(why) => {
            tracing::warn!(
                path = %path.display(),
                "prompt glyphs: the keyboard movie is not usable: {why} (build it with mandy's tools/pc_prompt_glyphs.py)"
            );
            None
        }
    }
}

/// The keyboard movie, read once.
fn movie() -> Option<&'static [u8]> {
    static MOVIE: OnceLock<Option<Vec<u8>>> = OnceLock::new();
    MOVIE.get_or_init(load).as_deref()
}

/// The movie to serve for a read of `file` at `offset` (inflating to `size` bytes): `None` leaves the read to the
/// archive. `keyboard` says whether the keyboard and mouse layout is on; it is asked only for the movie's read.
pub fn replacement(file: &str, offset: u64, size: u32, keyboard: impl FnOnce() -> bool) -> Option<&'static [u8]> {
    if !is_movie(file, offset, size) {
        if offset == MOVIE_OFFSET {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| {
                tracing::warn!(file, size, "prompt glyphs: a read at the glyph movie's offset is not the movie (another archive or size)")
            });
        }
        return None;
    }
    let keyboard = keyboard();
    let served = if keyboard { movie() } else { None };
    tracing::info!(
        keyboard,
        glyphs = if served.is_some() { "keyboard" } else { "the title's own" },
        "prompt glyphs: the title reads its glyph movie"
    );
    served
}

#[cfg(test)]
mod tests {
    use super::*;

    fn movie(len: usize, header: &[u8; 4], length: u32) -> Vec<u8> {
        let mut m = vec![0u8; len];
        m[..4].copy_from_slice(header);
        m[4..8].copy_from_slice(&length.to_le_bytes());
        m
    }

    #[test]
    fn the_title_s_read_is_recognised_by_file_offset_and_size() {
        assert!(is_movie(r"G:\data.rpf", MOVIE_OFFSET, MOVIE_SIZE));
        assert!(is_movie("C:/Games/GTA6/DATA.RPF", MOVIE_OFFSET, MOVIE_SIZE));
        assert!(is_movie("data.rpf", MOVIE_OFFSET, MOVIE_SIZE));
        assert!(!is_movie(r"G:\data.rpf", MOVIE_OFFSET + 0x1000, MOVIE_SIZE));
        assert!(!is_movie(r"G:\data.rpf", MOVIE_OFFSET, MOVIE_SIZE + 1));
        assert!(!is_movie(r"G:\script.rpf", MOVIE_OFFSET, MOVIE_SIZE));
        assert!(!is_movie(r"G:\old_data.rpf", MOVIE_OFFSET, MOVIE_SIZE));
        assert!(!is_movie("", MOVIE_OFFSET, MOVIE_SIZE));
    }

    #[test]
    fn a_replacement_must_be_the_size_of_the_movie_it_replaces() {
        assert!(valid(&movie(MOVIE_SIZE as usize, b"GFX*", MOVIE_SIZE)).is_ok());
        assert!(valid(&movie(MOVIE_SIZE as usize, b"FWS\x09", MOVIE_SIZE)).is_ok());
        assert!(valid(&movie(MOVIE_SIZE as usize - 1, b"GFX*", MOVIE_SIZE)).is_err(), "short");
        assert!(valid(&movie(MOVIE_SIZE as usize, b"GFX*", 100)).is_err(), "the header disagrees");
        assert!(valid(&movie(MOVIE_SIZE as usize, b"CWS\x09", MOVIE_SIZE)).is_err(), "compressed");
        assert!(valid(&[]).is_err());
    }

    #[test]
    fn a_read_of_something_else_never_asks_for_the_device() {
        let asked = std::cell::Cell::new(false);
        let keyboard = || {
            asked.set(true);
            true
        };
        assert!(replacement(r"G:\data.rpf", 0x1000, 28, keyboard).is_none());
        assert!(!asked.get());
    }

    #[test]
    fn a_pad_keeps_the_title_s_glyphs() {
        assert!(replacement(r"G:\data.rpf", MOVIE_OFFSET, MOVIE_SIZE, || false).is_none());
    }

    #[test]
    fn the_variable_names_a_file_or_turns_the_swap_off() {
        assert_eq!(source(None), Source::Search);
        assert_eq!(source(Some("".into())), Source::Search);
        assert_eq!(source(Some("off".into())), Source::Off);
        assert_eq!(source(Some("0".into())), Source::Off);
        assert_eq!(source(Some(r"D:\glyphs\mine.gfx".into())), Source::File(PathBuf::from(r"D:\glyphs\mine.gfx")));
    }

    #[test]
    fn the_movie_is_looked_for_beside_the_runtime_first() {
        let found = candidates(FILE);
        assert!(found.len() >= 2);
        assert!(found.iter().all(|p| p.file_name().is_some_and(|n| n == FILE)));
        assert_eq!(found.last(), Some(&PathBuf::from(FILE)));
    }
}
