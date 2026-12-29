//! Couche terminal : déclarations de l'API console de Windows, lecture des
//! touches, mode brut, presse-papiers. C'est le seul module avec de l'`unsafe`.

use std::collections::VecDeque;
use std::ffi::c_void;
use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

type Handle = *mut c_void;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Coord {
    x: i16,
    y: i16,
}

#[repr(C)]
#[derive(Default)]
struct ScreenInfo {
    size: Coord,
    cursor: Coord,
    attributes: u16,
    // Rectangle visible : gauche, haut, droite, bas.
    window: [i16; 4],
    max_size: Coord,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct KeyRecord {
    down: i32,
    repeat: u16,
    vk: u16,
    scan: u16,
    ch: u16,
    state: u32,
}

/// `INPUT_RECORD` : l'union fait 16 octets, soit exactement `KeyRecord`,
/// son membre le plus grand. On ne lit `key` que si `kind == KEY_EVENT`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct InputRecord {
    kind: u16,
    key: KeyRecord,
}

#[link(name = "kernel32")]
extern "system" {
    fn GetStdHandle(id: u32) -> Handle;
    fn GetConsoleMode(h: Handle, mode: *mut u32) -> i32;
    fn SetConsoleMode(h: Handle, mode: u32) -> i32;
    fn GetConsoleScreenBufferInfo(h: Handle, info: *mut ScreenInfo) -> i32;
    fn ReadConsoleInputW(h: Handle, buf: *mut InputRecord, len: u32, read: *mut u32) -> i32;
    fn PeekConsoleInputW(h: Handle, buf: *mut InputRecord, len: u32, read: *mut u32) -> i32;
    fn SetConsoleCtrlHandler(f: Option<unsafe extern "system" fn(u32) -> i32>, add: i32) -> i32;
    fn MultiByteToWideChar(cp: u32, flags: u32, s: *const u8, n: i32, w: *mut u16, wn: i32) -> i32;
    fn FileTimeToSystemTime(ft: *const u64, st: *mut [u16; 8]) -> i32;
    fn SystemTimeToTzSpecificLocalTime(tz: *const c_void, utc: *const [u16; 8], local: *mut [u16; 8]) -> i32;
    fn GlobalAlloc(flags: u32, bytes: usize) -> Handle;
    fn GlobalFree(h: Handle) -> Handle;
    fn GlobalLock(h: Handle) -> *mut c_void;
    fn GlobalUnlock(h: Handle) -> i32;
    fn GlobalSize(h: Handle) -> usize;
}

#[link(name = "user32")]
extern "system" {
    fn OpenClipboard(owner: Handle) -> i32;
    fn CloseClipboard() -> i32;
    fn EmptyClipboard() -> i32;
    fn GetClipboardData(format: u32) -> Handle;
    fn SetClipboardData(format: u32, h: Handle) -> Handle;
}

const STDIN: u32 = -10i32 as u32;
const STDOUT: u32 = -11i32 as u32;

const PROCESSED_INPUT: u32 = 0x1;
const LINE_INPUT: u32 = 0x2;
const ECHO_INPUT: u32 = 0x4;
const WINDOW_INPUT: u32 = 0x8;
const VT_INPUT: u32 = 0x200;
const PROCESSED_OUTPUT: u32 = 0x1;
const VT_OUTPUT: u32 = 0x4;

const KEY_EVENT: u16 = 1;
const RESIZE_EVENT: u16 = 4;
const CF_UNICODETEXT: u32 = 13;

fn std_handle(id: u32) -> Handle {
    unsafe { GetStdHandle(id) }
}

// ---------------------------------------------------------------- Modes

/// Photo des modes de la console, pour les remettre en place plus tard.
#[derive(Clone, Copy)]
pub struct Modes {
    input: u32,
    output: u32,
}

impl Modes {
    pub fn save() -> io::Result<Modes> {
        let mut m = Modes { input: 0, output: 0 };
        unsafe {
            if GetConsoleMode(std_handle(STDIN), &mut m.input) == 0
                || GetConsoleMode(std_handle(STDOUT), &mut m.output) == 0
            {
                return Err(io::Error::last_os_error());
            }
        }
        Ok(m)
    }

    pub fn restore(&self) {
        unsafe {
            SetConsoleMode(std_handle(STDIN), self.input);
            SetConsoleMode(std_handle(STDOUT), self.output);
        }
    }

    /// Les mêmes modes, avec les séquences ANSI activées en sortie.
    pub fn with_ansi(mut self) -> Modes {
        self.output |= PROCESSED_OUTPUT | VT_OUTPUT;
        self
    }
}

// ---------------------------------------------------------------- Touches

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Code {
    Char(char),
    Enter,
    Tab,
    Backspace,
    Delete,
    Esc,
    Up,
    Down,
    Left,
    Right,
    Home,
    End,
    PageUp,
    PageDown,
    F(u8),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Key {
    pub code: Code,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Key {
    pub fn new(code: Code) -> Key {
        Key { code, ctrl: false, alt: false, shift: false }
    }
    pub fn ctrl(c: char) -> Key {
        Key { ctrl: true, ..Key::new(Code::Char(c)) }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Event {
    Key(Key),
    Resize,
}

/// Console en mode brut. Les modes d'origine reviennent quand elle est détruite.
pub struct Terminal {
    saved: Modes,
    queue: VecDeque<Event>,
    high_surrogate: Option<u16>,
}

impl Terminal {
    pub fn raw() -> io::Result<Terminal> {
        let saved = Modes::save()?;
        let mut raw = saved.with_ansi();
        raw.input &= !(PROCESSED_INPUT | LINE_INPUT | ECHO_INPUT | VT_INPUT);
        raw.input |= WINDOW_INPUT;
        raw.restore();
        Ok(Terminal { saved, queue: VecDeque::new(), high_surrogate: None })
    }

    pub fn read(&mut self) -> io::Result<Event> {
        loop {
            if let Some(e) = self.queue.pop_front() {
                return Ok(e);
            }
            let mut rec = InputRecord::default();
            let mut n = 0;
            if unsafe { ReadConsoleInputW(std_handle(STDIN), &mut rec, 1, &mut n) } == 0 {
                return Err(io::Error::last_os_error());
            }
            if n == 0 {
                continue;
            }
            match rec.kind {
                KEY_EVENT => {
                    if let Some(k) = translate(&rec.key, &mut self.high_surrogate) {
                        for _ in 0..rec.key.repeat.max(1) {
                            self.queue.push_back(Event::Key(k));
                        }
                    }
                }
                RESIZE_EVENT => return Ok(Event::Resize),
                _ => {}
            }
        }
    }

    /// Vrai si d'autres frappes attendent déjà : signe d'un collage.
    pub fn has_pending_key(&self) -> bool {
        if !self.queue.is_empty() {
            return true;
        }
        let mut recs = [InputRecord::default(); 16];
        let mut n = 0;
        let ok = unsafe { PeekConsoleInputW(std_handle(STDIN), recs.as_mut_ptr(), 16, &mut n) };
        ok != 0 && recs[..n as usize].iter().any(|r| r.kind == KEY_EVENT && r.key.down != 0)
    }
}

impl Drop for Terminal {
    fn drop(&mut self) {
        self.saved.restore();
    }
}

fn translate(k: &KeyRecord, high: &mut Option<u16>) -> Option<Key> {
    const VK_ALT: u16 = 0x12;
    // Alt+pavé numérique livre son caractère au relâchement de Alt.
    if k.down == 0 && !(k.vk == VK_ALT && k.ch != 0) {
        return None;
    }
    let alt = k.state & 0x3 != 0;
    let ctrl = k.state & 0xC != 0;
    let shift = k.state & 0x10 != 0;
    let key = |code| Some(Key { code, ctrl, alt, shift });
    match k.vk {
        0x08 => return key(Code::Backspace),
        0x09 => return key(Code::Tab),
        0x0D => return key(Code::Enter),
        0x1B => return key(Code::Esc),
        0x21 => return key(Code::PageUp),
        0x22 => return key(Code::PageDown),
        0x23 => return key(Code::End),
        0x24 => return key(Code::Home),
        0x25 => return key(Code::Left),
        0x26 => return key(Code::Up),
        0x27 => return key(Code::Right),
        0x28 => return key(Code::Down),
        0x2E => return key(Code::Delete),
        0x70..=0x7B => return key(Code::F((k.vk - 0x6F) as u8)),
        _ => {}
    }
    // Ctrl+lettre. Ctrl+Alt ensemble, c'est AltGr : on garde le caractère.
    if ctrl && !alt {
        return match k.vk {
            0x41..=0x5A => key(Code::Char((k.vk as u8 as char).to_ascii_lowercase())),
            _ => None,
        };
    }
    let c = match k.ch {
        0 => return None,
        // Saut de ligne ou tabulation collés sans code de touche.
        0x0A | 0x0D => return Some(Key::new(Code::Enter)),
        0x09 => return Some(Key::new(Code::Tab)),
        0xD800..=0xDBFF => {
            *high = Some(k.ch);
            return None;
        }
        0xDC00..=0xDFFF => char::decode_utf16([high.take()?, k.ch]).next()?.ok()?,
        c => char::from_u32(c as u32)?,
    };
    if c.is_control() {
        return None;
    }
    let alt = alt && !ctrl && k.vk != VK_ALT;
    Some(Key { code: Code::Char(c), ctrl: false, alt, shift })
}

// ---------------------------------------------------------------- Écran

fn screen_info() -> Option<ScreenInfo> {
    let mut i = ScreenInfo::default();
    (unsafe { GetConsoleScreenBufferInfo(std_handle(STDOUT), &mut i) } != 0).then_some(i)
}

/// (colonnes, lignes) de la fenêtre visible.
pub fn size() -> (usize, usize) {
    match screen_info() {
        Some(i) => {
            let [l, t, r, b] = i.window.map(|v| v as i32);
            (((r - l + 1).max(1)) as usize, ((b - t + 1).max(1)) as usize)
        }
        None => (80, 25),
    }
}

pub fn cursor_column() -> usize {
    screen_info().map_or(0, |i| i.cursor.x.max(0) as usize)
}

/// Nombre de colonnes occupées par un caractère (approximation d'UAX #11).
pub fn char_width(c: char) -> usize {
    match c as u32 {
        0x300..=0x36F | 0x483..=0x489 | 0x591..=0x5BD | 0x610..=0x61A | 0x64B..=0x65F
        | 0x200B..=0x200F | 0x20D0..=0x20FF | 0xFE00..=0xFE0F | 0xFE20..=0xFE2F | 0xFEFF => 0,
        0x1100..=0x115F | 0x2E80..=0x303E | 0x3041..=0xA4CF | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F | 0x1F680..=0x1F6FF | 0x1F900..=0x1F9FF | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

// ---------------------------------------------------------------- Ctrl+C

static INTERRUPTED: AtomicBool = AtomicBool::new(false);

unsafe extern "system" fn on_ctrl(kind: u32) -> i32 {
    // 0 = Ctrl+C, 1 = Ctrl+Pause. La fermeture de la fenêtre suit son cours.
    if kind <= 1 {
        INTERRUPTED.store(true, Ordering::SeqCst);
        1
    } else {
        0
    }
}

/// Ctrl+C n'arrête plus le shell ; les programmes lancés le reçoivent toujours.
pub fn survive_ctrl_c() {
    unsafe {
        // Un parent a pu nous léguer « ignorer Ctrl+C », que nos enfants hériteraient.
        SetConsoleCtrlHandler(None, 0);
        SetConsoleCtrlHandler(Some(on_ctrl), 1);
    }
}

pub fn interrupted() -> bool {
    INTERRUPTED.load(Ordering::SeqCst)
}

pub fn clear_interrupted() {
    INTERRUPTED.store(false, Ordering::SeqCst);
}

// ---------------------------------------------------------------- Texte, dates

#[derive(Clone, Copy)]
pub enum CodePage {
    /// Fichiers Windows anciens (Windows-1252 en français).
    Ansi = 0,
    /// Sortie des programmes console (CP850 en français).
    Oem = 1,
}

/// UTF-8 si c'en est, sinon la page de codes demandée.
pub fn decode(bytes: &[u8], fallback: CodePage) -> String {
    if let Ok(s) = std::str::from_utf8(bytes) {
        return s.to_string();
    }
    let Ok(len) = i32::try_from(bytes.len()) else {
        return String::from_utf8_lossy(bytes).into_owned();
    };
    unsafe {
        let cp = fallback as u32;
        let n = MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, std::ptr::null_mut(), 0);
        let mut w = vec![0u16; n.max(0) as usize];
        MultiByteToWideChar(cp, 0, bytes.as_ptr(), len, w.as_mut_ptr(), n);
        String::from_utf16_lossy(&w)
    }
}

/// Formate un `FILETIME` en heure locale.
pub fn format_filetime(ft: u64) -> String {
    let (mut utc, mut t) = ([0u16; 8], [0u16; 8]);
    unsafe {
        if FileTimeToSystemTime(&ft, &mut utc) == 0
            || SystemTimeToTzSpecificLocalTime(std::ptr::null(), &utc, &mut t) == 0
        {
            return "????-??-?? ??:??".into();
        }
    }
    // année, mois, jour de la semaine, jour, heure, minute…
    format!("{:04}-{:02}-{:02} {:02}:{:02}", t[0], t[1], t[3], t[4], t[5])
}

// ---------------------------------------------------------------- Presse-papiers

pub fn clipboard_get() -> Option<String> {
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return None;
        }
        let mut text = None;
        let h = GetClipboardData(CF_UNICODETEXT);
        if !h.is_null() {
            let p = GlobalLock(h) as *const u16;
            if !p.is_null() {
                let all = std::slice::from_raw_parts(p, GlobalSize(h) / 2);
                let end = all.iter().position(|&c| c == 0).unwrap_or(all.len());
                text = Some(String::from_utf16_lossy(&all[..end]));
                GlobalUnlock(h);
            }
        }
        CloseClipboard();
        text
    }
}

pub fn clipboard_set(text: &str) -> bool {
    let wide: Vec<u16> = text.replace('\n', "\r\n").encode_utf16().chain([0]).collect();
    unsafe {
        if OpenClipboard(std::ptr::null_mut()) == 0 {
            return false;
        }
        let mut ok = false;
        const MOVEABLE: u32 = 2;
        let h = GlobalAlloc(MOVEABLE, wide.len() * 2);
        if !h.is_null() {
            let p = GlobalLock(h) as *mut u16;
            if !p.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr(), p, wide.len());
                GlobalUnlock(h);
                EmptyClipboard();
                ok = !SetClipboardData(CF_UNICODETEXT, h).is_null();
            }
            if !ok {
                GlobalFree(h); // sinon le bloc appartient désormais à Windows
            }
        }
        CloseClipboard();
        ok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(vk: u16, ch: u16, state: u32) -> KeyRecord {
        KeyRecord { down: 1, repeat: 1, vk, scan: 0, ch, state }
    }

    #[test]
    fn disposition_memoire() {
        assert_eq!(std::mem::size_of::<InputRecord>(), 20);
        assert_eq!(std::mem::size_of::<ScreenInfo>(), 22);
    }

    #[test]
    fn altgr_donne_un_caractere() {
        // AltGr+0 sur un clavier AZERTY : « @ », avec Ctrl gauche et Alt droit.
        let k = translate(&rec(0x30, '@' as u16, 0x9), &mut None).unwrap();
        assert_eq!(k, Key::new(Code::Char('@')));
    }

    #[test]
    fn ctrl_lettre_et_emoji() {
        assert_eq!(translate(&rec(0x53, 0x13, 0x8), &mut None), Some(Key::ctrl('s')));
        let mut high = None;
        assert_eq!(translate(&rec(0, 0xD83D, 0), &mut high), None);
        let k = translate(&rec(0, 0xDE00, 0), &mut high).unwrap();
        assert_eq!(k.code, Code::Char('😀'));
    }

    #[test]
    fn decodage_cp850() {
        assert_eq!(decode("é".as_bytes(), CodePage::Oem), "é");
        assert!(!decode(&[0x82], CodePage::Oem).is_empty());
    }
}
