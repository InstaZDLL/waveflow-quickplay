//! Previous / play-pause / next under the taskbar preview (Windows).
//!
//! Hovering QuickPlay's taskbar button shows a thumbnail of the player;
//! Windows lets a window put up to seven buttons under it, its *thumbnail
//! toolbar* (`ITaskbarList3::ThumbBarAddButtons`). QuickPlay puts the three
//! transport buttons there, so a track can be skipped or paused without
//! bringing the player forward. This is the whole of QuickPlay's presence
//! in the shell's media controls: the system media session (SMTC, the
//! media keys, the lock screen) is WaveFlow Desktop's.
//!
//! A click comes back as `WM_COMMAND` to the window, which winit owns: the
//! window is subclassed (`SetWindowSubclass`) to read that one message and
//! the taskbar's "button created" broadcast, everything else going on to
//! winit untouched. The subclass only queues what it saw and wakes the UI;
//! [`ThumbBar::commands`] hands it to the app on its next pass.
//!
//! The icons are drawn here, in the colour the taskbar's theme calls for,
//! at the small-icon size of the system: no resource to keep in step.

use crossbeam_channel::{Receiver, Sender};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::{
    DefSubclassProc, ITaskbarList3, RemoveWindowSubclass, SetWindowSubclass, TaskbarList,
    THBF_DISABLED, THBF_ENABLED, THBN_CLICKED, THB_FLAGS, THB_ICON, THB_TOOLTIP, THUMBBUTTON,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateIcon, DestroyIcon, GetSystemMetrics, RegisterWindowMessageW, HICON, SM_CXSMICON,
    WM_COMMAND, WM_NCDESTROY,
};

use crate::i18n::Strings;

/// What a click on the toolbar asks for.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Command {
    Previous,
    PlayPause,
    Next,
}

impl Command {
    const ALL: [Command; 3] = [Command::Previous, Command::PlayPause, Command::Next];

    /// The button's id, which `WM_COMMAND` carries back.
    const fn id(self) -> u32 {
        match self {
            Command::Previous => 1,
            Command::PlayPause => 2,
            Command::Next => 3,
        }
    }

    fn from_id(id: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.id() == id)
    }
}

/// What the subclass saw.
enum Signal {
    Clicked(Command),
    /// The taskbar (re)created the window's button: at first show, and
    /// again whenever Explorer restarts. The toolbar went with the old one.
    ButtonCreated,
}

/// What the subclass needs, owned by the window from `SetWindowSubclass`
/// to its `WM_NCDESTROY`.
struct Shared {
    signals: Sender<Signal>,
    ctx: egui::Context,
    button_created: u32,
}

/// Identifies this subclass among those of the window.
const SUBCLASS_ID: usize = 0x5146_5054; // "QFPT"

/// How many passes of the app may try to add the buttons before waiting
/// for the taskbar to announce its button: at start the window can exist a
/// few frames before the taskbar knows it.
const ADD_ATTEMPTS: u8 = 40;

/// What the toolbar shows, to touch the taskbar only when it changes.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Shown {
    playing: bool,
    enabled: bool,
    tips: [&'static str; 3],
}

pub struct ThumbBar {
    hwnd: HWND,
    taskbar: ITaskbarList3,
    icons: Icons,
    signals: Receiver<Signal>,
    /// Whether the taskbar holds the buttons; they can be added once per
    /// taskbar button, then only updated.
    added: bool,
    attempts_left: u8,
    shown: Option<Shown>,
}

impl ThumbBar {
    /// Subclasses the window `hwnd`, created by this thread, and prepares
    /// the toolbar. The buttons themselves go up with the first
    /// [`Self::sync`]. `None` when the taskbar cannot be reached or the
    /// window not subclassed: QuickPlay then runs without the toolbar.
    pub fn install(hwnd: *mut std::ffi::c_void, ctx: &egui::Context) -> Option<Self> {
        let hwnd = HWND(hwnd);
        // SAFETY: COM calls on the window's thread, where winit has
        // initialised OLE; the subclass data is a leaked box the subclass
        // procedure frees when the window is destroyed, or that is freed
        // here if the subclass is refused.
        unsafe {
            let taskbar: ITaskbarList3 = CoCreateInstance(&TaskbarList, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| tracing::debug!(error = %e, "taskbar toolbar: no ITaskbarList3"))
                .ok()?;
            taskbar
                .HrInit()
                .map_err(|e| tracing::debug!(error = %e, "taskbar toolbar: HrInit failed"))
                .ok()?;
            let icons = Icons::draw(GetSystemMetrics(SM_CXSMICON), taskbar_is_light())?;
            let (tx, rx) = crossbeam_channel::unbounded();
            let shared = Box::into_raw(Box::new(Shared {
                signals: tx,
                ctx: ctx.clone(),
                button_created: RegisterWindowMessageW(w!("TaskbarButtonCreated")),
            }));
            if !SetWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID, shared as usize).as_bool() {
                drop(Box::from_raw(shared));
                tracing::debug!("taskbar toolbar: the window could not be subclassed");
                return None;
            }
            Some(Self {
                hwnd,
                taskbar,
                icons,
                signals: rx,
                added: false,
                attempts_left: ADD_ATTEMPTS,
                shown: None,
            })
        }
    }

    /// The clicks since the last call, oldest first.
    pub fn commands(&mut self) -> Vec<Command> {
        let mut out = Vec::new();
        for signal in self.signals.try_iter() {
            match signal {
                Signal::Clicked(command) => out.push(command),
                Signal::ButtonCreated => {
                    self.added = false;
                    self.attempts_left = ADD_ATTEMPTS;
                    self.shown = None;
                }
            }
        }
        out
    }

    /// Brings the toolbar in line with the player: the middle button reads
    /// pause while `playing`, all three are greyed without `enabled` (an
    /// empty queue), the tooltips follow the interface language.
    pub fn sync(&mut self, playing: bool, enabled: bool, t: &'static Strings) {
        let want = Shown {
            playing,
            enabled,
            tips: [
                t.tip_previous,
                if playing { t.tip_pause } else { t.tip_play },
                t.tip_next,
            ],
        };
        if self.shown == Some(want) || (!self.added && self.attempts_left == 0) {
            return;
        }
        let buttons = self.buttons(want);
        // SAFETY: `hwnd` is this thread's window and outlives `self`; the
        // icons in `buttons` live as long as `self`.
        let result = unsafe {
            if self.added {
                self.taskbar.ThumbBarUpdateButtons(self.hwnd, &buttons)
            } else {
                self.taskbar.ThumbBarAddButtons(self.hwnd, &buttons)
            }
        };
        match result {
            Ok(()) => {
                if !self.added {
                    tracing::debug!("taskbar toolbar added");
                }
                self.added = true;
                self.shown = Some(want);
            }
            Err(e) if self.added => {
                tracing::debug!(error = %e, "taskbar toolbar not updated");
                // Not retried on every pass: the next real change tries again.
                self.shown = Some(want);
            }
            Err(e) => {
                self.attempts_left -= 1;
                if self.attempts_left == 0 {
                    tracing::debug!(error = %e, "taskbar toolbar not added; waiting for the taskbar");
                }
            }
        }
    }

    fn buttons(&self, shown: Shown) -> [THUMBBUTTON; 3] {
        let icons = [
            self.icons.previous,
            if shown.playing {
                self.icons.pause
            } else {
                self.icons.play
            },
            self.icons.next,
        ];
        let mut buttons = [THUMBBUTTON::default(); 3];
        for (i, command) in Command::ALL.into_iter().enumerate() {
            let button = &mut buttons[i];
            button.dwMask = THB_ICON | THB_TOOLTIP | THB_FLAGS;
            button.iId = command.id();
            button.hIcon = icons[i];
            button.dwFlags = if shown.enabled {
                THBF_ENABLED
            } else {
                THBF_DISABLED
            };
            write_tip(&mut button.szTip, without_shortcut(shown.tips[i]));
        }
        buttons
    }
}

/// Reads the toolbar's clicks and the taskbar's broadcast off the window's
/// messages; everything, those included, then goes on to winit.
unsafe extern "system" fn subclass(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _id: usize,
    data: usize,
) -> LRESULT {
    // SAFETY: `data` is the `Shared` leaked by `install`, alive until the
    // `WM_NCDESTROY` handled here, after which the subclass is gone and
    // this is not called again.
    unsafe {
        if msg == WM_NCDESTROY {
            let _ = RemoveWindowSubclass(hwnd, Some(subclass), SUBCLASS_ID);
            drop(Box::from_raw(data as *mut Shared));
            return DefSubclassProc(hwnd, msg, wparam, lparam);
        }
        let shared = &*(data as *const Shared);
        let signal = if msg == WM_COMMAND && ((wparam.0 >> 16) & 0xffff) as u32 == THBN_CLICKED {
            Command::from_id((wparam.0 & 0xffff) as u32).map(Signal::Clicked)
        } else if msg == shared.button_created {
            Some(Signal::ButtonCreated)
        } else {
            None
        };
        if let Some(signal) = signal {
            let _ = shared.signals.send(signal);
            shared.ctx.request_repaint();
        }
        DefSubclassProc(hwnd, msg, wparam, lparam)
    }
}

/// The four glyphs as icons; destroyed with the toolbar.
struct Icons {
    previous: HICON,
    play: HICON,
    pause: HICON,
    next: HICON,
}

impl Icons {
    fn draw(size: i32, light_taskbar: bool) -> Option<Self> {
        let size = size.clamp(16, 64) as usize;
        // Dark glyphs on a light taskbar, white on a dark one.
        let rgb = if light_taskbar {
            [0x1f, 0x1f, 0x1f]
        } else {
            [0xff, 0xff, 0xff]
        };
        let make = |glyph: Glyph| -> Option<HICON> {
            let bgra = rasterize(glyph, size, rgb);
            // One bit per pixel, rows padded to 16 bits, all clear: with
            // 32-bit colour the alpha channel decides what shows.
            let mask = vec![0u8; size.div_ceil(16) * 2 * size];
            // SAFETY: both buffers hold what the given size and depths
            // call for; CreateIcon copies them.
            unsafe {
                CreateIcon(
                    None,
                    size as i32,
                    size as i32,
                    1,
                    32,
                    mask.as_ptr(),
                    bgra.as_ptr(),
                )
            }
            .map_err(|e| tracing::debug!(error = %e, "taskbar toolbar: icon not created"))
            .ok()
        };
        // Built one by one so a failure drops (and destroys) those made.
        let mut icons = Self {
            previous: HICON::default(),
            play: HICON::default(),
            pause: HICON::default(),
            next: HICON::default(),
        };
        icons.previous = make(Glyph::Previous)?;
        icons.play = make(Glyph::Play)?;
        icons.pause = make(Glyph::Pause)?;
        icons.next = make(Glyph::Next)?;
        Some(icons)
    }
}

impl Drop for Icons {
    fn drop(&mut self) {
        for icon in [self.previous, self.play, self.pause, self.next] {
            if !icon.is_invalid() {
                // SAFETY: an icon this struct created and nothing else frees.
                let _ = unsafe { DestroyIcon(icon) };
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Glyph {
    Previous,
    Play,
    Pause,
    Next,
}

/// Whether the point (`x`, `y`) of the unit square, y downwards, is inside
/// `glyph`.
fn covers(glyph: Glyph, x: f32, y: f32) -> bool {
    // A triangle pointing right: its base on `x = left`, `half` high on
    // each side of the middle, its tip at (`tip`, 0.5).
    let triangle = |left: f32, tip: f32, half: f32, x: f32| {
        x >= left && x <= tip && (y - 0.5).abs() <= half * (tip - x) / (tip - left)
    };
    let bar = |from: f32, to: f32, x: f32| x >= from && x <= to && (0.2..=0.8).contains(&y);
    match glyph {
        Glyph::Play => triangle(0.27, 0.83, 0.32, x),
        Glyph::Pause => bar(0.23, 0.42, x) || bar(0.58, 0.77, x),
        Glyph::Next => triangle(0.18, 0.66, 0.3, x) || bar(0.69, 0.82, x),
        // Next, mirrored.
        Glyph::Previous => covers(Glyph::Next, 1.0 - x, y),
    }
}

/// `glyph` as `size`×`size` pixels of straight-alpha BGRA, top row first,
/// each pixel's alpha the share of a 4×4 grid of samples the glyph covers.
fn rasterize(glyph: Glyph, size: usize, rgb: [u8; 3]) -> Vec<u8> {
    const GRID: usize = 4;
    let mut out = Vec::with_capacity(size * size * 4);
    for py in 0..size {
        for px in 0..size {
            let mut hits = 0;
            for sy in 0..GRID {
                for sx in 0..GRID {
                    let x = (px as f32 + (sx as f32 + 0.5) / GRID as f32) / size as f32;
                    let y = (py as f32 + (sy as f32 + 0.5) / GRID as f32) / size as f32;
                    hits += usize::from(covers(glyph, x, y));
                }
            }
            let alpha = (hits * 255 / (GRID * GRID)) as u8;
            out.extend_from_slice(&[rgb[2], rgb[1], rgb[0], alpha]);
        }
    }
    out
}

/// A tooltip of the player without its keyboard shortcut ("Next (N)" →
/// "Next"): the key belongs to the player's window, not to the taskbar.
fn without_shortcut(tip: &str) -> &str {
    tip.find(['(', '（'])
        .map_or(tip, |at| &tip[..at])
        .trim_end()
}

/// Copies `tip` into a button's fixed tooltip buffer, cut to fit on a
/// character boundary, always terminated.
fn write_tip(buffer: &mut [u16; 260], tip: &str) {
    let mut at = 0;
    for ch in tip.chars() {
        let mut units = [0u16; 2];
        let units = ch.encode_utf16(&mut units);
        if at + units.len() >= buffer.len() {
            break;
        }
        buffer[at..at + units.len()].copy_from_slice(units);
        at += units.len();
    }
    buffer[at] = 0;
}

/// Whether the taskbar is drawn light: the *system* theme, which is the
/// taskbar's, not the apps' one. Dark when it cannot be read, the default
/// of Windows 11.
fn taskbar_is_light() -> bool {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD};
    let key: Vec<u16> = "Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "SystemUsesLightTheme\0".encode_utf16().collect();
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    // SAFETY: documented call; the strings are terminated and `data` is the
    // four bytes `size` announces.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_DWORD,
            std::ptr::null_mut(),
            (&mut data as *mut u32).cast(),
            &mut size,
        )
    };
    status == 0 && data != 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_round_trip_and_unknown_ids_are_nothing() {
        for command in Command::ALL {
            assert_eq!(Command::from_id(command.id()), Some(command));
        }
        assert_eq!(Command::from_id(0), None);
        assert_eq!(Command::from_id(4), None);
    }

    #[test]
    fn tooltips_lose_their_shortcut_in_every_language() {
        assert_eq!(without_shortcut("Next (N)"), "Next");
        assert_eq!(without_shortcut("Play (Space)"), "Play");
        assert_eq!(without_shortcut("前へ（P）"), "前へ");
        assert_eq!(without_shortcut("Pause"), "Pause");
        for lang in crate::i18n::Lang::ALL {
            let t = lang.strings();
            for tip in [t.tip_previous, t.tip_play, t.tip_pause, t.tip_next] {
                let short = without_shortcut(tip);
                assert!(!short.is_empty(), "{tip}");
                assert!(!short.contains(['(', '（', ')', '）']), "{tip}");
                assert_eq!(short, short.trim(), "{tip}");
            }
        }
    }

    #[test]
    fn a_tooltip_is_cut_to_the_buffer_and_terminated() {
        let mut buffer = [0xffffu16; 260];
        write_tip(&mut buffer, "Next");
        assert_eq!(&buffer[..5], &[78, 101, 120, 116, 0]);
        // Astral characters take two units: never half of one, and the
        // terminator always fits.
        let long = "𝄞".repeat(200);
        write_tip(&mut buffer, &long);
        let end = buffer.iter().position(|&u| u == 0).expect("terminated");
        assert_eq!(end, 258);
        assert!(String::from_utf16(&buffer[..end]).is_ok());
    }

    /// The alpha of pixel (`x`, `y`) of a `size`-wide raster.
    fn alpha(raster: &[u8], size: usize, x: usize, y: usize) -> u8 {
        raster[(y * size + x) * 4 + 3]
    }

    #[test]
    fn glyphs_are_drawn_where_they_should_be() {
        let size = 32;
        let white = [0xff, 0xff, 0xff];
        let play = rasterize(Glyph::Play, size, white);
        assert_eq!(play.len(), size * size * 4);
        // Full in the middle of the triangle, empty in the corners and
        // past its tip.
        assert_eq!(alpha(&play, size, 12, 16), 255);
        assert_eq!(alpha(&play, size, 0, 0), 0);
        assert_eq!(alpha(&play, size, 30, 16), 0);
        assert_eq!(alpha(&play, size, 24, 4), 0);

        let pause = rasterize(Glyph::Pause, size, white);
        assert_eq!(alpha(&pause, size, 10, 16), 255);
        assert_eq!(alpha(&pause, size, 16, 16), 0, "the gap between the bars");
        assert_eq!(alpha(&pause, size, 21, 16), 255);

        // Previous is next seen in a mirror.
        let next = rasterize(Glyph::Next, size, white);
        let previous = rasterize(Glyph::Previous, size, white);
        for y in 0..size {
            for x in 0..size {
                assert_eq!(
                    alpha(&next, size, x, y),
                    alpha(&previous, size, size - 1 - x, y)
                );
            }
        }
        assert_eq!(
            alpha(&next, size, 24, 16),
            255,
            "the bar after the triangle"
        );
    }

    #[test]
    fn the_colour_is_stored_blue_first() {
        let raster = rasterize(Glyph::Pause, 16, [0x10, 0x20, 0x30]);
        assert_eq!(&raster[..3], &[0x30, 0x20, 0x10]);
    }
}
