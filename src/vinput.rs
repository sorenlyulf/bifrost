//! Virtual keyboard / pointer for the agent desktop (zwp_virtual_keyboard_v1,
//! zwlr_virtual_pointer_v1). Runs as `bifrost vinput ...` with WAYLAND_DISPLAY
//! pointing at the agent desktop, so it never touches the user's session.
//! Works like wtype: a keymap is generated for exactly the keys needed.

use anyhow::{anyhow, bail, Context, Result};
use std::io::Write;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::time::{Duration, Instant};
use wayland_client::{
    protocol::{wl_pointer, wl_registry, wl_seat::WlSeat},
    Connection, Dispatch, QueueHandle,
};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1,
};

#[derive(Default)]
struct State {
    seat: Option<WlSeat>,
    kbd_mgr: Option<ZwpVirtualKeyboardManagerV1>,
    ptr_mgr: Option<ZwlrVirtualPointerManagerV1>,
}

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        st: &mut Self,
        reg: &wl_registry::WlRegistry,
        ev: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global { name, interface, version } = ev {
            match interface.as_str() {
                "wl_seat" if st.seat.is_none() => st.seat = Some(reg.bind(name, version.min(7), qh, ())),
                "zwp_virtual_keyboard_manager_v1" => st.kbd_mgr = Some(reg.bind(name, 1, qh, ())),
                "zwlr_virtual_pointer_manager_v1" => st.ptr_mgr = Some(reg.bind(name, version.min(2), qh, ())),
                _ => {}
            }
        }
    }
}

macro_rules! no_events {
    ($($t:ty),*) => {$(
        impl Dispatch<$t, ()> for State {
            fn event(_: &mut Self, _: &$t, _: <$t as wayland_client::Proxy>::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {}
        }
    )*};
}
no_events!(WlSeat, ZwpVirtualKeyboardManagerV1, ZwpVirtualKeyboardV1, ZwlrVirtualPointerManagerV1, ZwlrVirtualPointerV1);

fn connect() -> Result<(Connection, State, QueueHandle<State>, wayland_client::EventQueue<State>)> {
    let conn = Connection::connect_to_env().context("cannot reach the agent desktop's Wayland display")?;
    let mut q = conn.new_event_queue();
    let qh = q.handle();
    conn.display().get_registry(&qh, ());
    let mut st = State::default();
    q.roundtrip(&mut st)?;
    q.roundtrip(&mut st)?;
    Ok((conn, st, qh, q))
}

/// Named keys -> keysym.
fn named_keysym(name: &str) -> Option<u32> {
    let k = match name.to_ascii_lowercase().as_str() {
        "return" | "enter" => 0xff0d,
        "tab" => 0xff09,
        "escape" | "esc" => 0xff1b,
        "backspace" => 0xff08,
        "delete" | "del" => 0xffff,
        "insert" => 0xff63,
        "home" => 0xff50,
        "end" => 0xff57,
        "left" => 0xff51,
        "up" => 0xff52,
        "right" => 0xff53,
        "down" => 0xff54,
        "pageup" | "page_up" | "prior" => 0xff55,
        "pagedown" | "page_down" | "next" => 0xff56,
        "space" => 0x20,
        "menu" => 0xff67,
        "print" => 0xff61,
        f if f.starts_with('f') && f.len() <= 3 => {
            let n: u32 = f[1..].parse().ok()?;
            if !(1..=24).contains(&n) {
                return None;
            }
            0xffbe + n - 1
        }
        _ => return None,
    };
    Some(k)
}

fn char_keysym(c: char) -> u32 {
    match c {
        '\n' => 0xff0d,
        '\t' => 0xff09,
        '\u{8}' => 0xff08,
        '\u{1b}' => 0xff1b,
        c if (' '..='~').contains(&c) || ('\u{a0}'..='\u{ff}').contains(&c) => c as u32,
        c => 0x0100_0000 + c as u32,
    }
}

fn keysym_name(ks: u32) -> String {
    let named = match ks {
        0xff0d => "Return", 0xff09 => "Tab", 0xff1b => "Escape", 0xff08 => "BackSpace", 0xffff => "Delete",
        0xff63 => "Insert", 0xff50 => "Home", 0xff57 => "End", 0xff51 => "Left", 0xff52 => "Up",
        0xff53 => "Right", 0xff54 => "Down", 0xff55 => "Prior", 0xff56 => "Next", 0xff67 => "Menu",
        0xff61 => "Print", _ => "",
    };
    if !named.is_empty() {
        return named.to_string();
    }
    match ks {
        0xffbe..=0xffd5 => format!("F{}", ks - 0xffbe + 1),
        0x0100_0000.. => format!("U{:04X}", ks - 0x0100_0000),
        _ => format!("U{:04X}", ks),
    }
}

struct Keyboard {
    kbd: ZwpVirtualKeyboardV1,
    /// keysym -> evdev keycode
    codes: Vec<u32>,
}

/// Modifier bits in the default xkb mapping.
fn mod_mask(m: &str) -> Result<u32> {
    Ok(match m.to_ascii_lowercase().as_str() {
        "shift" => 1,
        "ctrl" | "control" => 4,
        "alt" | "mod1" => 8,
        "super" | "logo" | "win" | "meta" | "cmd" | "mod4" => 64,
        o => bail!("unknown modifier {o}"),
    })
}

fn make_keyboard(st: &State, qh: &QueueHandle<State>, syms: &[u32]) -> Result<Keyboard> {
    let mgr = st.kbd_mgr.as_ref().ok_or_else(|| anyhow!("compositor has no virtual keyboard support"))?;
    let seat = st.seat.as_ref().ok_or_else(|| anyhow!("no wl_seat"))?;
    let kbd = mgr.create_virtual_keyboard(seat, qh, ());
    let mut uniq: Vec<u32> = syms.to_vec();
    uniq.sort();
    uniq.dedup();
    let mut km = String::from("xkb_keymap {\nxkb_keycodes \"bifrost\" {\nminimum = 8;\n");
    km.push_str(&format!("maximum = {};\n", 9 + uniq.len() + 8));
    for i in 0..uniq.len() {
        km.push_str(&format!("<K{}> = {};\n", i + 1, i + 9));
    }
    // modifier keys so the compositor's xkb state knows the modifiers
    let mods = [("LFSH", "Shift_L", "Shift"), ("LCTL", "Control_L", "Control"), ("LALT", "Alt_L", "Mod1"), ("LWIN", "Super_L", "Mod4")];
    for (i, (k, _, _)) in mods.iter().enumerate() {
        km.push_str(&format!("<{k}> = {};\n", 9 + uniq.len() + i));
    }
    km.push_str("};\nxkb_types \"bifrost\" { include \"complete\" };\nxkb_compatibility \"bifrost\" { include \"complete\" };\nxkb_symbols \"bifrost\" {\n");
    for (i, ks) in uniq.iter().enumerate() {
        km.push_str(&format!("key <K{}> {{[ {} ]}};\n", i + 1, keysym_name(*ks)));
    }
    for (k, sym, m) in mods {
        km.push_str(&format!("key <{k}> {{[ {sym} ]}};\nmodifier_map {m} {{ <{k}> }};\n"));
    }
    km.push_str("};\n};\n");
    let mut bytes = km.into_bytes();
    bytes.push(0);
    let fd = unsafe {
        let raw = libc::memfd_create(c"bifrost-keymap".as_ptr(), libc::MFD_CLOEXEC);
        if raw < 0 {
            bail!("memfd_create failed: {}", std::io::Error::last_os_error());
        }
        OwnedFd::from_raw_fd(raw)
    };
    let mut f = std::fs::File::from(fd);
    f.write_all(&bytes)?;
    kbd.keymap(1, f.as_fd(), bytes.len() as u32);
    let codes = uniq.clone();
    Ok(Keyboard { kbd, codes })
}

fn ms(start: Instant) -> u32 {
    start.elapsed().as_millis() as u32
}

pub fn run(args: &[String]) -> Result<()> {
    let (conn, st, qh, mut q) = connect()?;
    let mut st = st;
    let start = Instant::now();
    let pause = |d: u64| std::thread::sleep(Duration::from_millis(d));
    match args.first().map(|s| s.as_str()) {
        Some("type") => {
            let text = args.get(1).cloned().unwrap_or_default();
            let syms: Vec<u32> = text.chars().map(char_keysym).collect();
            if syms.is_empty() {
                return Ok(());
            }
            let kb = make_keyboard(&st, &qh, &syms)?;
            q.roundtrip(&mut st)?;
            pause(30);
            for ks in syms {
                let code = kb.codes.iter().position(|c| *c == ks).unwrap() as u32 + 1;
                kb.kbd.key(ms(start), code, 1);
                kb.kbd.key(ms(start), code, 0);
                conn.flush()?;
                pause(4);
            }
            q.roundtrip(&mut st)?;
            pause(30);
            kb.kbd.destroy();
        }
        Some("key") => {
            let chord = args.get(1).cloned().unwrap_or_default();
            let parts: Vec<&str> = chord.split('+').map(str::trim).filter(|s| !s.is_empty()).collect();
            let (key, mods) = parts.split_last().ok_or_else(|| anyhow!("no key"))?;
            let ks = match named_keysym(key) {
                Some(k) => k,
                None if key.chars().count() == 1 => char_keysym(key.chars().next().unwrap().to_ascii_lowercase()),
                None => bail!("unknown key {key}"),
            };
            let mut mask = 0;
            for m in mods {
                mask |= mod_mask(m)?;
            }
            let kb = make_keyboard(&st, &qh, &[ks])?;
            q.roundtrip(&mut st)?;
            pause(30);
            kb.kbd.modifiers(mask, 0, 0, 0);
            kb.kbd.key(ms(start), 1, 1);
            kb.kbd.key(ms(start), 1, 0);
            kb.kbd.modifiers(0, 0, 0, 0);
            q.roundtrip(&mut st)?;
            pause(30);
            kb.kbd.destroy();
        }
        Some("scroll") => {
            let dy: i32 = args.get(1).and_then(|v| v.parse().ok()).unwrap_or(0);
            let dx: i32 = args.get(2).and_then(|v| v.parse().ok()).unwrap_or(0);
            let mgr = st.ptr_mgr.as_ref().ok_or_else(|| anyhow!("compositor has no virtual pointer support"))?;
            let ptr = mgr.create_virtual_pointer(st.seat.as_ref(), &qh, ());
            q.roundtrip(&mut st)?;
            for (axis, steps) in [(wl_pointer::Axis::VerticalScroll, dy), (wl_pointer::Axis::HorizontalScroll, dx)] {
                if steps == 0 {
                    continue;
                }
                for _ in 0..steps.unsigned_abs() {
                    let s = steps.signum();
                    ptr.axis_source(wl_pointer::AxisSource::Wheel);
                    ptr.axis_discrete(ms(start), axis, 15.0 * s as f64, s);
                    ptr.frame();
                    conn.flush()?;
                    pause(15);
                }
            }
            q.roundtrip(&mut st)?;
            ptr.destroy();
        }
        Some("hold") => {
            // Keep a virtual pointer attached for the life of the desktop. A headless
            // seat has no pointer otherwise, so apps never listen for clicks and
            // sway's `seat - cursor` moves/clicks reach nobody.
            let mgr = st.ptr_mgr.as_ref().ok_or_else(|| anyhow!("compositor has no virtual pointer support"))?;
            let _ptr = mgr.create_virtual_pointer(st.seat.as_ref(), &qh, ());
            q.roundtrip(&mut st)?;
            // Returns when the desktop (the Wayland connection) goes away.
            while q.blocking_dispatch(&mut st).is_ok() {}
            return Ok(());
        }
        _ => bail!("usage: bifrost vinput type <text> | key <chord> | scroll <dy> [dx] | hold"),
    }
    conn.flush()?;
    Ok(())
}
