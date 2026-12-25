//! Where the main window opens on Windows. Every monitor can have a scale of its own there, and a position in
//! logical pixels means a different place on each of them. Listen therefore keeps the window's position in the
//! primary monitor's logical pixels: winit creates a window there first and places it with that scale.

use listen_core::settings::{Rect, Restored, WindowState};

/// A monitor's work area (without the taskbar) in physical pixels, and its scale.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Monitor {
    pub area: Rect,
    pub scale: f32,
}

/// `WindowState::restore` across `monitors` (primary first), with the interface at `zoom`: the window opens on
/// the one it has to move the least for, no larger than that one.
pub fn restore(saved: &WindowState, monitors: &[Monitor], min: (f32, f32), zoom: f32) -> Restored {
    let Some(primary) = monitors.first() else { return saved.restore(&[], min, true) };
    let on = |m: &Monitor| saved.restore_scaled(&[m.area], min, true, primary.scale, m.scale, zoom);
    let moved = |open: &Restored| match (open.position, saved.x, saved.y) {
        (Some((x, y)), Some(sx), Some(sy)) => (x - sx).abs() + (y - sy).abs(),
        _ => f32::MAX,
    };
    monitors
        .iter()
        .map(on)
        .filter(|open| open.position.is_some())
        .min_by(|a, b| moved(a).total_cmp(&moved(b)))
        .unwrap_or_else(|| on(primary))
}

/// The monitors, the primary one first.
#[cfg(windows)]
pub fn monitors() -> Vec<Monitor> {
    use windows_sys::Win32::Foundation::{LPARAM, RECT};
    use windows_sys::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
    use windows_sys::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    /// `found` is the `Vec<(primary, monitor)>` below.
    unsafe extern "system" fn add(monitor: HMONITOR, _: HDC, _: *mut RECT, found: LPARAM) -> i32 {
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        let (mut dpi, mut dpi_y) = (96, 96);
        // SAFETY: `monitor` comes from Windows, the out pointers are valid locals, `found` is the vector
        // `EnumDisplayMonitors` was called with and is used by nobody else meanwhile.
        unsafe {
            if GetMonitorInfoW(monitor, &mut info) != 0 {
                GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
                let r = info.rcWork;
                let area = Rect::new(
                    r.left as f32,
                    r.top as f32,
                    (r.right - r.left) as f32,
                    (r.bottom - r.top) as f32,
                );
                let found = &mut *(found as *mut Vec<(bool, Monitor)>);
                let primary = info.dwFlags & MONITORINFOF_PRIMARY != 0;
                found.push((primary, Monitor { area, scale: dpi as f32 / 96.0 }));
            }
        }
        1
    }

    let mut found: Vec<(bool, Monitor)> = Vec::new();
    // SAFETY: `add` runs only during this call and gets a pointer to `found`, which outlives it.
    unsafe {
        EnumDisplayMonitors(std::ptr::null_mut(), std::ptr::null(), Some(add), &raw mut found as LPARAM)
    };
    found.sort_by_key(|(primary, _)| !primary);
    found.into_iter().map(|(_, monitor)| monitor).collect()
}

/// The scale of the primary monitor.
#[cfg(windows)]
pub fn primary_scale() -> f32 {
    monitors().first().map_or(1.0, |m| m.scale)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIN: (f32, f32) = (480.0, 120.0);

    fn at(x: f32, y: f32) -> WindowState {
        WindowState { width: 1000.0, height: 600.0, x: Some(x), y: Some(y), ..Default::default() }
    }

    fn monitor(x: f32, y: f32, w: f32, h: f32, scale: f32) -> Monitor {
        Monitor { area: Rect::new(x, y, w, h), scale }
    }

    #[test]
    fn one_scaled_monitor_keeps_the_place_and_fits_the_size() {
        let laptop = [monitor(0.0, 0.0, 1920.0, 1032.0, 1.5)];
        assert_eq!(restore(&at(100.0, 50.0), &laptop, MIN, 1.0).position, Some((100.0, 50.0)));
        // 1920x1032 at 150 % is 1280x688: a window saved on a larger monitor fits it.
        let big = WindowState { width: 1600.0, height: 950.0, ..at(-32000.0, -32000.0) };
        let open = restore(&big, &laptop, MIN, 1.0);
        assert_eq!((open.size, open.position), ((1280.0, 688.0), None));
    }

    #[test]
    fn each_monitor_counts_in_its_own_scale() {
        // A laptop at 150 % (primary) with a 100 % monitor to its right.
        let two = [monitor(0.0, 0.0, 1920.0, 1032.0, 1.5), monitor(1920.0, 0.0, 1920.0, 1040.0, 1.0)];
        // At physical 2520,60 on the second one: kept, and 1600 wide is not too large there.
        let saved = WindowState { width: 1300.0, height: 950.0, ..at(1680.0, 40.0) };
        let open = restore(&saved, &two, MIN, 1.0);
        assert_eq!((open.size, open.position), ((1300.0, 950.0), Some((1680.0, 40.0))));
        // The same two the other way round: physical 2100,60 on the scaled one.
        let two = [monitor(0.0, 0.0, 1920.0, 1040.0, 1.0), monitor(1920.0, 0.0, 2880.0, 1752.0, 1.5)];
        assert_eq!(restore(&at(2100.0, 60.0), &two, MIN, 1.0).position, Some((2100.0, 60.0)));
    }

    #[test]
    fn the_zoom_neither_moves_nor_shrinks_the_window() {
        // 1800x900 real pixels at 900,75: fits a 1920x1032 one at 150 %, moved in as far as it needs.
        let laptop = [monitor(0.0, 0.0, 1920.0, 1032.0, 1.5)];
        let saved = WindowState { width: 1600.0, height: 800.0, ..at(600.0, 50.0) };
        let open = restore(&saved, &laptop, MIN, 0.75);
        let (x, y) = open.position.expect("a place");
        assert_eq!((open.size, x.round(), y.round()), ((1600.0, 800.0), 80.0, 50.0));
        // 1125x675 of them.
        let saved = WindowState { width: 500.0, height: 300.0, ..at(100.0, 50.0) };
        let open = restore(&saved, &laptop, MIN, 1.5);
        let (x, y) = open.position.expect("a place");
        assert_eq!((open.size, x.round(), y.round()), ((500.0, 300.0), 100.0, 50.0));
    }

    #[test]
    fn no_monitors_no_place() {
        assert_eq!(restore(&at(10.0, 10.0), &[], MIN, 1.0).position, None);
    }

    #[cfg(windows)]
    #[test]
    fn this_machine_has_a_monitor_a_window_can_come_back_to() {
        let found = monitors();
        let first = found.first().expect("a monitor");
        assert!(first.area.w >= 640.0 && first.area.h >= 480.0 && first.scale >= 1.0, "{found:?}");
        let (x, y) = (first.area.x / first.scale + 20.0, first.area.y / first.scale + 20.0);
        let saved = WindowState { width: 500.0, height: 300.0, ..at(x, y) };
        assert_eq!(restore(&saved, &found, MIN, 1.0).position, Some((x, y)));
    }
}
