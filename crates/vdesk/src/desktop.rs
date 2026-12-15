use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use image::codecs::png::PngEncoder;
use image::{ColorType, ImageEncoder, Rgb, RgbImage};
use serde::Deserialize;
use uuid::Uuid;
use vdesk_protocol::{
    AccessibilityNode, AccessibilityScope, AccessibilitySnapshot, Action, CaptureRequest, Geometry,
    MouseButton, Point, Rect, WindowSummary,
};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{
    Atom, AtomEnum, ConnectionExt as _, ImageFormat, ImageOrder, Visualtype, Window,
};

const A11Y_SNAPSHOT: &str = include_str!("../assets/a11y_snapshot.py");

pub struct DriverCapture {
    pub png: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub cursor: Option<Point>,
    pub cursor_included: bool,
    pub active_window: Option<WindowSummary>,
}

pub trait DesktopDriver: Send + Sync {
    fn geometry(&self) -> Geometry;
    fn hardware_acceleration(&self) -> bool {
        false
    }
    fn capture(&self, request: &CaptureRequest) -> Result<DriverCapture>;
    fn execute(&self, action: &Action) -> Result<()>;
    fn release_held_input(&self) -> Result<()>;
    fn windows(&self) -> Result<Vec<WindowSummary>> {
        bail!("window inspection is unavailable")
    }
    fn focus_window(&self, _window_id: &str) -> Result<()> {
        bail!("window focus is unavailable")
    }
    fn read_clipboard(&self, _max_bytes: usize) -> Result<String> {
        bail!("clipboard read is unavailable")
    }
    fn write_clipboard(&self, _text: &str) -> Result<()> {
        bail!("clipboard write is unavailable")
    }
    fn launch(&self, _argv: &[String]) -> Result<u32> {
        bail!("application launch is unavailable")
    }
    fn accessibility_snapshot(&self, _scope: AccessibilityScope) -> Result<AccessibilitySnapshot> {
        bail!("accessibility is unavailable")
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptAccessibility {
    nodes: Vec<AccessibilityNode>,
    truncated: bool,
}

#[derive(Debug, Clone)]
pub struct X11Driver {
    display: String,
    geometry: Geometry,
    hardware_acceleration: bool,
    session_bus: Option<String>,
}

impl X11Driver {
    pub fn connect(display: impl Into<String>, dpi: u16, scale: u16) -> Result<Self> {
        let display = display.into();
        let (connection, screen_number) = x11rb::connect(Some(&display))
            .with_context(|| format!("connect to X display {display}"))?;
        let screen = &connection.setup().roots[screen_number];
        let hardware_acceleration = connection
            .query_extension(b"DRI3")
            .context("query X11 DRI3 extension")?
            .reply()
            .context("read X11 DRI3 extension reply")?
            .present;
        let geometry = Geometry {
            width: u32::from(screen.width_in_pixels),
            height: u32::from(screen.height_in_pixels),
            dpi,
            scale,
        };
        geometry.validate().context("validate X display geometry")?;
        Ok(Self { display, geometry, hardware_acceleration, session_bus: None })
    }

    pub fn with_session_bus(mut self, address: impl Into<String>) -> Self {
        self.session_bus = Some(address.into());
        self
    }

    fn pointer(&self) -> Result<Point> {
        let (connection, screen_number) = x11rb::connect(Some(&self.display))
            .with_context(|| format!("connect to X display {}", self.display))?;
        let screen = &connection.setup().roots[screen_number];
        let pointer = connection
            .query_pointer(screen.root)
            .context("query X pointer")?
            .reply()
            .context("read X pointer reply")?;
        Ok(Point { x: i32::from(pointer.root_x), y: i32::from(pointer.root_y) })
    }

    fn run_xdotool<I, S>(&self, args: I, operation: &'static str) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        let mut child = Command::new("xdotool")
            .env("DISPLAY", &self.display)
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .with_context(|| format!("start xdotool for {operation}"))?;
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(status) = child.try_wait().context("poll xdotool")? {
                let mut stderr = Vec::new();
                if let Some(pipe) = child.stderr.take() {
                    let _ = pipe.take(4096).read_to_end(&mut stderr);
                }
                let stderr_text = String::from_utf8_lossy(&stderr);
                if status.success() && !xdotool_reported_unknown_key(&stderr_text) {
                    return Ok(());
                }
                if xdotool_reported_unknown_key(&stderr_text) {
                    bail!("xdotool rejected an unknown key name during {operation}");
                }
                bail!("xdotool could not complete {operation}");
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("xdotool exceeded the {operation} deadline");
            }
            thread::sleep(Duration::from_millis(5));
        }
    }

    fn move_pointer(&self, target: Point, duration_ms: u64) -> Result<()> {
        let start = self.pointer()?;
        if start == target {
            return Ok(());
        }
        if duration_ms == 0 {
            return self.run_xdotool(
                ["mousemove", "--sync", &target.x.to_string(), &target.y.to_string()],
                "pointer move",
            );
        }

        let steps = (duration_ms / 16).clamp(2, 120) as i64;
        let sleep = Duration::from_millis((duration_ms / steps as u64).max(1));
        let mut last = start;
        for step in 1..=steps {
            let x = i64::from(start.x) + (i64::from(target.x) - i64::from(start.x)) * step / steps;
            let y = i64::from(start.y) + (i64::from(target.y) - i64::from(start.y)) * step / steps;
            let point = Point { x: x as i32, y: y as i32 };
            if point != last {
                self.run_xdotool(
                    ["mousemove", "--sync", &point.x.to_string(), &point.y.to_string()],
                    "pointer move",
                )?;
                last = point;
            }
            thread::sleep(sleep);
        }
        Ok(())
    }

    fn button_number(button: MouseButton) -> &'static str {
        match button {
            MouseButton::Left => "1",
            MouseButton::Middle => "2",
            MouseButton::Right => "3",
        }
    }

    fn normalize_key(key: &str) -> Cow<'_, str> {
        if let [byte] = key.as_bytes() {
            return if byte.is_ascii_uppercase() {
                Cow::Owned(key.to_ascii_lowercase())
            } else {
                Cow::Borrowed(key)
            };
        }

        if let Some(rest) = key.strip_prefix(['f', 'F'])
            && !rest.starts_with('0')
            && let Ok(number) = rest.parse::<u8>()
            && (1..=24).contains(&number)
        {
            return Cow::Owned(format!("F{number}"));
        }

        let folded: String = key
            .bytes()
            .filter(|byte| !matches!(byte, b'_' | b'-'))
            .map(|byte| char::from(byte.to_ascii_lowercase()))
            .collect();

        if let Some(digit) = folded.strip_prefix("kp").or_else(|| folded.strip_prefix("numpad"))
            && let [byte @ b'0'..=b'9'] = digit.as_bytes()
        {
            return Cow::Owned(format!("KP_{}", char::from(*byte)));
        }

        let canonical = match folded.as_str() {
            "ctrl" | "control" => "ctrl",
            "controll" | "ctrll" | "lctrl" | "leftctrl" | "leftcontrol" | "controlleft" => {
                "Control_L"
            }
            "controlr" | "ctrlr" | "rctrl" | "rightctrl" | "rightcontrol" | "controlright" => {
                "Control_R"
            }
            "alt" | "option" | "opt" => "alt",
            "altl" | "lalt" | "leftalt" | "altleft" | "leftoption" | "optionleft" => "Alt_L",
            "altr" | "ralt" | "rightalt" | "altright" | "rightoption" | "optionright" => "Alt_R",
            "shift" => "shift",
            "shiftl" | "lshift" | "leftshift" | "shiftleft" => "Shift_L",
            "shiftr" | "rshift" | "rightshift" | "shiftright" => "Shift_R",
            "super" | "win" | "windows" | "cmd" | "command" | "gui" => "super",
            "superl" | "lsuper" | "leftsuper" | "superleft" | "leftwin" | "winleft" | "leftcmd"
            | "cmdleft" | "leftmeta" | "metaleft" => "Super_L",
            "superr" | "rsuper" | "rightsuper" | "superright" | "rightwin" | "winright"
            | "rightcmd" | "cmdright" | "rightmeta" | "metaright" => "Super_R",
            "meta" => "meta",
            "enter" | "return" => "Return",
            "esc" | "escape" => "Escape",
            "tab" => "Tab",
            "backtab" | "isolefttab" => "ISO_Left_Tab",
            "space" | "spacebar" => "space",
            "backspace" | "bs" => "BackSpace",
            "delete" | "del" => "Delete",
            "insert" | "ins" => "Insert",
            "home" => "Home",
            "end" => "End",
            "pageup" | "pgup" | "prior" => "Page_Up",
            "pagedown" | "pgdn" | "pgdown" | "next" => "Page_Down",
            "up" | "arrowup" => "Up",
            "down" | "arrowdown" => "Down",
            "left" | "arrowleft" => "Left",
            "right" | "arrowright" => "Right",
            "capslock" => "Caps_Lock",
            "numlock" => "Num_Lock",
            "scrolllock" => "Scroll_Lock",
            "print" | "printscreen" | "prtsc" | "prtscr" => "Print",
            "pause" | "break" => "Pause",
            "menu" | "contextmenu" => "Menu",
            "kpenter" | "numpadenter" => "KP_Enter",
            "kpadd" | "numpadadd" => "KP_Add",
            "kpsubtract" | "numpadsubtract" => "KP_Subtract",
            "kpmultiply" | "numpadmultiply" => "KP_Multiply",
            "kpdivide" | "numpaddivide" => "KP_Divide",
            "kpdecimal" | "numpaddecimal" => "KP_Decimal",
            "plus" => "plus",
            "minus" | "dash" => "minus",
            "equal" | "equals" => "equal",
            "underscore" => "underscore",
            "comma" => "comma",
            "period" | "dot" => "period",
            "slash" => "slash",
            "backslash" => "backslash",
            "semicolon" => "semicolon",
            "colon" => "colon",
            "apostrophe" | "quote" => "apostrophe",
            "quotedbl" => "quotedbl",
            "grave" | "backquote" | "backtick" => "grave",
            "asciitilde" | "tilde" => "asciitilde",
            "bracketleft" => "bracketleft",
            "bracketright" => "bracketright",
            "braceleft" => "braceleft",
            "braceright" => "braceright",
            "parenleft" => "parenleft",
            "parenright" => "parenright",
            "exclam" => "exclam",
            "at" => "at",
            "numbersign" => "numbersign",
            "dollar" => "dollar",
            "percent" => "percent",
            "asciicircum" => "asciicircum",
            "ampersand" => "ampersand",
            "asterisk" => "asterisk",
            "less" => "less",
            "greater" => "greater",
            "question" => "question",
            "bar" => "bar",
            _ => return Cow::Borrowed(key),
        };
        Cow::Borrowed(canonical)
    }

    fn with_modifiers<F>(&self, modifiers: &[String], body: F) -> Result<()>
    where
        F: FnOnce() -> Result<()>,
    {
        let mut pressed = Vec::with_capacity(modifiers.len());
        let mut result = Ok(());
        for key in modifiers {
            let normalized = Self::normalize_key(key);
            if let Err(error) =
                self.run_xdotool(["keydown", normalized.as_ref()], "modifier key down")
            {
                result = Err(error);
                break;
            }
            pressed.push(normalized);
        }
        if result.is_ok() {
            result = body();
        }
        for key in pressed.iter().rev() {
            if let Err(error) = self.run_xdotool(["keyup", key.as_ref()], "modifier key up")
                && result.is_ok()
            {
                result = Err(error);
            }
        }
        result
    }

    fn key_chord(keys: &[String]) -> String {
        keys.iter().map(|key| Self::normalize_key(key)).collect::<Vec<_>>().join("+")
    }

    fn capture_x11(&self, request: &CaptureRequest) -> Result<DriverCapture> {
        request.validate(self.geometry).context("validate capture request")?;
        let (connection, screen_number) = x11rb::connect(Some(&self.display))
            .with_context(|| format!("connect to X display {}", self.display))?;
        let setup = connection.setup();
        let screen = &setup.roots[screen_number];
        let region = request.region.unwrap_or(vdesk_protocol::Rect {
            x: 0,
            y: 0,
            width: self.geometry.width,
            height: self.geometry.height,
        });
        let width = u16::try_from(region.width).context("capture width exceeds X11 range")?;
        let height = u16::try_from(region.height).context("capture height exceeds X11 range")?;
        let reply = connection
            .get_image(
                ImageFormat::Z_PIXMAP,
                screen.root,
                i16::try_from(region.x).context("capture x exceeds X11 range")?,
                i16::try_from(region.y).context("capture y exceeds X11 range")?,
                width,
                height,
                u32::MAX,
            )
            .context("request X11 framebuffer")?
            .reply()
            .context("read X11 framebuffer")?;

        let format = setup
            .pixmap_formats
            .iter()
            .find(|format| format.depth == reply.depth)
            .context("find X11 pixmap format")?;
        let visual = find_visual(screen.root_visual, screen)
            .context("find X11 root visual channel masks")?;
        let bytes_per_pixel = usize::from(format.bits_per_pixel).div_ceil(8);
        if !matches!(bytes_per_pixel, 2..=4) {
            bail!("unsupported X11 pixel width: {} bits", format.bits_per_pixel);
        }
        let scanline_bits = usize::from(width) * usize::from(format.bits_per_pixel);
        let padded_bits = scanline_bits.div_ceil(usize::from(format.scanline_pad))
            * usize::from(format.scanline_pad);
        let stride = padded_bits / 8;
        let expected = stride * usize::from(height);
        if reply.data.len() < expected {
            bail!("short X11 framebuffer response");
        }

        let lsb_first = setup.image_byte_order == ImageOrder::LSB_FIRST;
        let mut image = RgbImage::new(region.width, region.height);
        for y in 0..usize::from(height) {
            for x in 0..usize::from(width) {
                let offset = y * stride + x * bytes_per_pixel;
                let pixel = read_pixel(&reply.data[offset..offset + bytes_per_pixel], lsb_first);
                image.put_pixel(
                    x as u32,
                    y as u32,
                    Rgb([
                        channel(pixel, visual.red_mask),
                        channel(pixel, visual.green_mask),
                        channel(pixel, visual.blue_mask),
                    ]),
                );
            }
        }

        let pointer = connection
            .query_pointer(screen.root)
            .context("query cursor for capture")?
            .reply()
            .context("read cursor position")?;
        let desktop_cursor = Point { x: i32::from(pointer.root_x), y: i32::from(pointer.root_y) };
        let local_cursor = Point { x: desktop_cursor.x - region.x, y: desktop_cursor.y - region.y };
        let cursor_visible = local_cursor.x >= 0
            && local_cursor.y >= 0
            && (local_cursor.x as u32) < region.width
            && (local_cursor.y as u32) < region.height;
        if request.include_cursor && cursor_visible {
            draw_cursor_marker(&mut image, local_cursor);
        }

        let active_window =
            active_window_summary(&connection, screen.root, self.geometry).ok().flatten();

        let mut png = Vec::new();
        PngEncoder::new(&mut png)
            .write_image(image.as_raw(), region.width, region.height, ColorType::Rgb8.into())
            .context("encode PNG")?;
        Ok(DriverCapture {
            png,
            width: region.width,
            height: region.height,
            cursor: Some(desktop_cursor),
            cursor_included: request.include_cursor && cursor_visible,
            active_window,
        })
    }

    fn x11_windows(&self) -> Result<Vec<WindowSummary>> {
        let (connection, screen_number) = x11rb::connect(Some(&self.display))
            .with_context(|| format!("connect to X display {}", self.display))?;
        let root = connection.setup().roots[screen_number].root;
        let clients_atom = atom(&connection, b"_NET_CLIENT_LIST")?;
        let atoms = WindowAtoms::intern(&connection)?;
        let active = window_property(&connection, root, atoms.active)?.unwrap_or(0);
        let clients = connection
            .get_property(false, root, clients_atom, AtomEnum::WINDOW, 0, 16_384)
            .context("request X11 client list")?
            .reply()
            .context("read X11 client list")?
            .value32()
            .map(Iterator::collect::<Vec<_>>)
            .unwrap_or_default();
        let mut windows = Vec::with_capacity(clients.len());
        for window in clients {
            if let Some(summary) =
                window_summary(&connection, root, window, active, self.geometry, &atoms)?
            {
                windows.push(summary);
            }
        }
        Ok(windows)
    }

    fn type_ascii(&self, text: &str, delay_ms: u64) -> Result<()> {
        let lines = split_ascii_lines(text);
        let delay = delay_ms.to_string();
        for (index, line) in lines.iter().enumerate() {
            if !line.is_empty() {
                let args: Vec<OsString> = vec![
                    "type".into(),
                    "--clearmodifiers".into(),
                    "--delay".into(),
                    delay.as_str().into(),
                    "--".into(),
                    line.as_str().into(),
                ];
                self.run_xdotool(args, "text input")?;
            }
            if index + 1 < lines.len() {
                self.run_xdotool(["key", "--clearmodifiers", "Return"], "text newline")?;
            }
        }
        Ok(())
    }

    fn paste_text(&self, text: &str) -> Result<()> {
        self.write_clipboard(text)?;
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            if self.read_clipboard(text.len().saturating_add(1)).is_ok_and(|value| value == text) {
                break;
            }
            if Instant::now() >= deadline {
                bail!("Unicode clipboard selection did not become ready within 2 seconds");
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.run_xdotool(["key", "--clearmodifiers", "ctrl+v"], "Unicode text paste")
    }
}

impl DesktopDriver for X11Driver {
    fn geometry(&self) -> Geometry {
        self.geometry
    }

    fn hardware_acceleration(&self) -> bool {
        self.hardware_acceleration
    }

    fn capture(&self, request: &CaptureRequest) -> Result<DriverCapture> {
        self.capture_x11(request)
    }

    fn execute(&self, action: &Action) -> Result<()> {
        action.validate(self.geometry).context("validate desktop action")?;
        match action {
            Action::Move { x, y, duration_ms } => {
                self.move_pointer(Point { x: *x, y: *y }, *duration_ms)
            }
            Action::Click { x, y, button, count, modifiers } => {
                self.move_pointer(Point { x: *x, y: *y }, 0)?;
                self.with_modifiers(modifiers, || {
                    self.run_xdotool(
                        [
                            "click",
                            "--repeat",
                            &count.to_string(),
                            "--delay",
                            "80",
                            Self::button_number(*button),
                        ],
                        "click",
                    )
                })
            }
            Action::MouseDown { button } => {
                self.run_xdotool(["mousedown", Self::button_number(*button)], "mouse button down")
            }
            Action::MouseUp { button } => {
                self.run_xdotool(["mouseup", Self::button_number(*button)], "mouse button up")
            }
            Action::Drag { from, to, button, duration_ms, modifiers } => {
                self.move_pointer(*from, 0)?;
                self.with_modifiers(modifiers, || {
                    self.run_xdotool(
                        ["mousedown", Self::button_number(*button)],
                        "drag button down",
                    )?;
                    let result = self.move_pointer(*to, *duration_ms);
                    let release = self
                        .run_xdotool(["mouseup", Self::button_number(*button)], "drag button up");
                    result.and(release)
                })
            }
            Action::Scroll { dx, dy, at } => {
                if let Some(point) = at {
                    self.move_pointer(*point, 0)?;
                }
                if *dy != 0 {
                    let button = if *dy > 0 { "5" } else { "4" };
                    self.run_xdotool(
                        ["click", "--repeat", &dy.unsigned_abs().to_string(), button],
                        "vertical scroll",
                    )?;
                }
                if *dx != 0 {
                    let button = if *dx > 0 { "7" } else { "6" };
                    self.run_xdotool(
                        ["click", "--repeat", &dx.unsigned_abs().to_string(), button],
                        "horizontal scroll",
                    )?;
                }
                Ok(())
            }
            Action::TypeText { text, delay_ms } => {
                if text.is_ascii() {
                    self.type_ascii(text, *delay_ms)
                } else {
                    self.paste_text(text)
                }
            }
            Action::KeyPress { keys, repeat } => self.run_xdotool(
                [
                    "key",
                    "--clearmodifiers",
                    "--repeat",
                    &repeat.to_string(),
                    &Self::key_chord(keys),
                ],
                "key press",
            ),
            Action::KeyDown { key } => {
                self.run_xdotool(["keydown", Self::normalize_key(key).as_ref()], "key down")
            }
            Action::KeyUp { key } => {
                self.run_xdotool(["keyup", Self::normalize_key(key).as_ref()], "key up")
            }
            Action::Hold { keys, duration_ms } => self.with_modifiers(keys, || {
                thread::sleep(Duration::from_millis(*duration_ms));
                Ok(())
            }),
            Action::Wait { duration_ms } => {
                thread::sleep(Duration::from_millis(*duration_ms));
                Ok(())
            }
        }
    }

    fn release_held_input(&self) -> Result<()> {
        let mut first_error = None;
        for button in ["1", "2", "3"] {
            if let Err(error) = self.run_xdotool(["mouseup", button], "input cleanup") {
                first_error.get_or_insert(error);
            }
        }
        for key in ["ctrl", "alt", "shift", "super", "meta"] {
            if let Err(error) = self.run_xdotool(["keyup", key], "input cleanup") {
                first_error.get_or_insert(error);
            }
        }
        if let Some(error) = first_error { Err(error) } else { Ok(()) }
    }

    fn windows(&self) -> Result<Vec<WindowSummary>> {
        self.x11_windows()
    }

    fn focus_window(&self, window_id: &str) -> Result<()> {
        let id = parse_window_id(window_id)?;
        self.run_xdotool(["windowactivate", "--sync", &id.to_string()], "window focus")
    }

    fn read_clipboard(&self, max_bytes: usize) -> Result<String> {
        let mut child = Command::new("xclip")
            .env("DISPLAY", &self.display)
            .args(["-selection", "clipboard", "-out"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("start clipboard reader")?;
        let stdout = child.stdout.take().context("capture clipboard output")?;
        let reader = thread::spawn(move || -> std::io::Result<Vec<u8>> {
            let mut bytes = Vec::new();
            stdout.take((max_bytes + 1) as u64).read_to_end(&mut bytes)?;
            Ok(bytes)
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let status = loop {
            if let Some(status) = child.try_wait().context("poll clipboard reader")? {
                break status;
            }
            if Instant::now() >= deadline {
                let _ = child.kill();
                let _ = child.wait();
                bail!("clipboard read exceeded the 5 second deadline");
            }
            thread::sleep(Duration::from_millis(5));
        };
        let bytes = reader
            .join()
            .map_err(|_| anyhow::anyhow!("clipboard reader thread panicked"))?
            .context("read clipboard")?;
        if !status.success() {
            bail!("clipboard does not currently contain text");
        }
        if bytes.len() > max_bytes {
            bail!("clipboard text exceeds the size limit");
        }
        String::from_utf8(bytes).context("clipboard text is not valid UTF-8")
    }

    fn write_clipboard(&self, text: &str) -> Result<()> {
        let mut child = Command::new("xclip")
            .env("DISPLAY", &self.display)
            .args(["-selection", "clipboard", "-in"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("start clipboard writer")?;
        child
            .stdin
            .take()
            .context("open clipboard input")?
            .write_all(text.as_bytes())
            .context("write clipboard")?;
        let status = child.wait().context("wait for clipboard writer")?;
        if !status.success() {
            bail!("clipboard write failed");
        }
        Ok(())
    }

    fn launch(&self, argv: &[String]) -> Result<u32> {
        let (program, args) = argv.split_first().context("application argv is empty")?;
        let mut command = if matches!(program.as_str(), "chromium" | "chromium-browser") {
            chromium_command(args)?
        } else {
            let mut cmd = Command::new(program);
            cmd.args(args);
            cmd
        };
        command
            .env("DISPLAY", &self.display)
            .env("NO_AT_BRIDGE", "0")
            .env("ACCESSIBILITY_ENABLED", "1")
            .env("GTK_A11Y", "atspi");
        if let Some(address) = &self.session_bus {
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        let mut child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .with_context(|| format!("launch {program}"))?;
        let pid = child.id();
        std::thread::Builder::new()
            .name(format!("vdesk-reap-{pid}"))
            .spawn(move || {
                let _ = child.wait();
            })
            .context("start application reaper")?;
        Ok(pid)
    }

    fn accessibility_snapshot(&self, scope: AccessibilityScope) -> Result<AccessibilitySnapshot> {
        let scope_arg = match scope {
            AccessibilityScope::All => "all",
            AccessibilityScope::Active => "active",
        };
        let width = self.geometry.width.to_string();
        let height = self.geometry.height.to_string();
        let mut command = Command::new("python3");
        command.args(["-c", A11Y_SNAPSHOT, scope_arg, &width, &height]);
        command.env("DISPLAY", &self.display);
        if let Some(address) = &self.session_bus {
            command.env("DBUS_SESSION_BUS_ADDRESS", address);
        }
        let output = command
            .stdin(Stdio::null())
            .stderr(Stdio::piped())
            .output()
            .context("start AT-SPI snapshot helper")?;
        if !output.status.success() {
            match stderr_summary(&output.stderr) {
                Some(detail) => bail!("AT-SPI snapshot helper failed: {detail}"),
                None => bail!("AT-SPI snapshot helper failed"),
            }
        }
        if output.stdout.len() > 4 * 1024 * 1024 {
            bail!("AT-SPI snapshot exceeded size limit");
        }
        let snapshot: ScriptAccessibility =
            serde_json::from_slice(&output.stdout).context("parse AT-SPI snapshot")?;
        Ok(AccessibilitySnapshot {
            snapshot_id: format!("a11y-{}", Uuid::new_v4()),
            nodes: snapshot.nodes,
            truncated: snapshot.truncated,
        })
    }
}

pub fn chromium_command<I, S>(extra_args: I) -> Result<Command>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    let binary = ["/usr/bin/chromium", "/usr/bin/chromium-browser"]
        .into_iter()
        .find(|path| Path::new(path).exists())
        .context("could not find Chromium (/usr/bin/chromium or /usr/bin/chromium-browser)")?;
    let extra: Vec<OsString> =
        extra_args.into_iter().map(|arg| arg.as_ref().to_os_string()).collect();
    let mut command = Command::new(binary);
    if chromium_needs_no_sandbox() && !extra.iter().any(|arg| arg == "--no-sandbox") {
        command.arg("--no-sandbox");
    }
    command.args([
        "--no-first-run",
        "--no-default-browser-check",
        "--password-store=basic",
        "--force-renderer-accessibility",
    ]);
    if !chromium_args_specify_window_mode(&extra) {
        command.arg("--start-maximized");
    }
    command.args(extra);
    Ok(command)
}

fn chromium_args_specify_window_mode(extra: &[OsString]) -> bool {
    extra.iter().any(|arg| {
        let text = arg.to_string_lossy();
        matches!(
            text.as_ref(),
            "--start-maximized" | "--start-fullscreen" | "--kiosk" | "--window-size" | "--app"
        ) || text.starts_with("--window-size=")
            || text.starts_with("--app=")
    })
}

fn stderr_summary(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let line = text.lines().rev().map(str::trim).find(|line| !line.is_empty())?;
    let summary: String = line.chars().take(240).collect();
    Some(summary)
}

fn chromium_needs_no_sandbox() -> bool {
    if fs::read_to_string("/proc/self/status").ok().is_some_and(|status| cap_bnd_is_empty(&status))
    {
        return true;
    }
    fs::read_to_string("/proc/sys/kernel/unprivileged_userns_clone")
        .ok()
        .is_some_and(|value| value.trim() == "0")
}

fn cap_bnd_is_empty(proc_status: &str) -> bool {
    proc_status.lines().find_map(|line| line.strip_prefix("CapBnd:")).is_some_and(|hex| {
        let trimmed = hex.trim();
        !trimmed.is_empty() && trimmed.bytes().all(|byte| byte == b'0')
    })
}

fn xdotool_reported_unknown_key(stderr: &str) -> bool {
    stderr.contains("No such key name")
}

fn split_ascii_lines(text: &str) -> Vec<String> {
    let normalized = text.replace("\r\n", "\n");
    normalized.split(['\n', '\r']).map(str::to_owned).collect()
}

struct WindowAtoms {
    active: Atom,
    name: Atom,
    utf8: Atom,
    window_type: Atom,
    desktop: Atom,
    dock: Atom,
}

impl WindowAtoms {
    fn intern<C: Connection>(connection: &C) -> Result<Self> {
        Ok(Self {
            active: atom(connection, b"_NET_ACTIVE_WINDOW")?,
            name: atom(connection, b"_NET_WM_NAME")?,
            utf8: atom(connection, b"UTF8_STRING")?,
            window_type: atom(connection, b"_NET_WM_WINDOW_TYPE")?,
            desktop: atom(connection, b"_NET_WM_WINDOW_TYPE_DESKTOP")?,
            dock: atom(connection, b"_NET_WM_WINDOW_TYPE_DOCK")?,
        })
    }
}

fn active_window_summary<C: Connection>(
    connection: &C,
    root: Window,
    desktop: Geometry,
) -> Result<Option<WindowSummary>> {
    let atoms = WindowAtoms::intern(connection)?;
    let Some(active) = window_property(connection, root, atoms.active)? else {
        return Ok(None);
    };
    window_summary(connection, root, active, active, desktop, &atoms)
}

fn window_summary<C: Connection>(
    connection: &C,
    root: Window,
    window: Window,
    active: Window,
    desktop: Geometry,
    atoms: &WindowAtoms,
) -> Result<Option<WindowSummary>> {
    if window == 0 || window == root {
        return Ok(None);
    }
    let window_types = connection
        .get_property(false, window, atoms.window_type, AtomEnum::ATOM, 0, 32)?
        .reply()?
        .value32()
        .map(Iterator::collect::<Vec<_>>)
        .unwrap_or_default();
    if window_types
        .iter()
        .any(|kind| matches!(*kind, value if value == atoms.desktop || value == atoms.dock))
    {
        return Ok(None);
    }
    let geometry = match connection.get_geometry(window)?.reply() {
        Ok(value) if value.width > 0 && value.height > 0 => value,
        _ => return Ok(None),
    };
    let translated = connection
        .translate_coordinates(window, root, 0, 0)?
        .reply()
        .context("translate window coordinates")?;
    if i32::from(translated.dst_x) >= desktop.width as i32
        || i32::from(translated.dst_y) >= desktop.height as i32
        || i32::from(translated.dst_x) + i32::from(geometry.width) <= 0
        || i32::from(translated.dst_y) + i32::from(geometry.height) <= 0
    {
        return Ok(None);
    }
    let title = text_property(connection, window, atoms.name, atoms.utf8)?
        .or_else(|| {
            text_property(connection, window, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into())
                .ok()
                .flatten()
        })
        .unwrap_or_default();
    Ok(Some(WindowSummary {
        id: format!("0x{window:x}"),
        title,
        bounds: Rect {
            x: i32::from(translated.dst_x),
            y: i32::from(translated.dst_y),
            width: u32::from(geometry.width),
            height: u32::from(geometry.height),
        },
        active: window == active,
    }))
}

fn atom<C: Connection>(connection: &C, name: &[u8]) -> Result<Atom> {
    connection
        .intern_atom(false, name)
        .context("request X11 atom")?
        .reply()
        .context("read X11 atom")
        .map(|reply| reply.atom)
}

fn window_property<C: Connection>(
    connection: &C,
    window: Window,
    property: Atom,
) -> Result<Option<Window>> {
    Ok(connection
        .get_property(false, window, property, AtomEnum::WINDOW, 0, 1)?
        .reply()?
        .value32()
        .and_then(|mut values| values.next()))
}

fn text_property<C: Connection>(
    connection: &C,
    window: Window,
    property: Atom,
    property_type: Atom,
) -> Result<Option<String>> {
    let reply =
        connection.get_property(false, window, property, property_type, 0, 16_384)?.reply()?;
    if reply.value.is_empty() {
        return Ok(None);
    }
    Ok(Some(String::from_utf8_lossy(&reply.value).trim_end_matches('\0').to_owned()))
}

fn parse_window_id(value: &str) -> Result<u32> {
    let parsed = if let Some(hex) = value.strip_prefix("0x") {
        u32::from_str_radix(hex, 16)
    } else {
        value.parse()
    };
    parsed.context("window ID must be a decimal or 0x-prefixed integer")
}

fn find_visual(visual_id: u32, screen: &x11rb::protocol::xproto::Screen) -> Option<&Visualtype> {
    screen
        .allowed_depths
        .iter()
        .flat_map(|depth| depth.visuals.iter())
        .find(|visual| visual.visual_id == visual_id)
}

fn read_pixel(bytes: &[u8], lsb_first: bool) -> u32 {
    if lsb_first {
        bytes
            .iter()
            .enumerate()
            .fold(0_u32, |pixel, (index, byte)| pixel | (u32::from(*byte) << (index * 8)))
    } else {
        bytes.iter().fold(0_u32, |pixel, byte| (pixel << 8) | u32::from(*byte))
    }
}

fn channel(pixel: u32, mask: u32) -> u8 {
    if mask == 0 {
        return 0;
    }
    let shift = mask.trailing_zeros();
    let maximum = mask >> shift;
    let value = (pixel & mask) >> shift;
    ((u64::from(value) * 255 + u64::from(maximum) / 2) / u64::from(maximum)) as u8
}

fn draw_cursor_marker(image: &mut RgbImage, cursor: Point) {
    const ARROW: &[(i32, i32)] = &[
        (0, 0),
        (0, 1),
        (0, 2),
        (0, 3),
        (0, 4),
        (0, 5),
        (0, 6),
        (1, 1),
        (1, 2),
        (1, 3),
        (1, 4),
        (1, 5),
        (2, 2),
        (2, 3),
        (2, 4),
        (3, 3),
        (3, 4),
        (4, 4),
        (2, 5),
        (3, 6),
        (4, 7),
    ];
    for &(dx, dy) in ARROW {
        let x = cursor.x + dx;
        let y = cursor.y + dy;
        if x >= 0 && y >= 0 && (x as u32) < image.width() && (y as u32) < image.height() {
            image.put_pixel(x as u32, y as u32, Rgb([255, 255, 255]));
            if x + 1 < image.width() as i32 {
                image.put_pixel((x + 1) as u32, y as u32, Rgb([0, 0, 0]));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixels_decode_in_both_orders() {
        assert_eq!(read_pixel(&[0x11, 0x22, 0x33, 0x44], true), 0x4433_2211);
        assert_eq!(read_pixel(&[0x11, 0x22, 0x33, 0x44], false), 0x1122_3344);
    }

    #[test]
    fn channel_masks_scale_to_eight_bits() {
        assert_eq!(channel(0x00ff_0000, 0x00ff_0000), 255);
        assert_eq!(channel(0x0000_7c00, 0x0000_7c00), 255);
        assert_eq!(channel(0, 0x00ff_0000), 0);
    }

    #[test]
    fn key_chords_are_deterministic() {
        assert_eq!(X11Driver::key_chord(&["CTRL".into(), "S".into()]), "ctrl+s");
        assert_eq!(
            X11Driver::key_chord(&["Control".into(), "Shift".into(), "V".into()]),
            "ctrl+shift+v"
        );
        assert_eq!(X11Driver::key_chord(&["Alt".into(), "f4".into()]), "alt+F4");
        assert_eq!(X11Driver::key_chord(&["Cmd".into(), "ArrowLeft".into()]), "super+Left");
        assert_eq!(X11Driver::key_chord(&["CTRL".into(), "PLUS".into()]), "ctrl+plus");
    }

    #[test]
    fn key_normalization_preserves_x11_case_and_maps_common_aliases() {
        for (input, expected) in [
            ("Enter", "Return"),
            ("return", "Return"),
            ("ESC", "Escape"),
            ("escape", "Escape"),
            ("backspace", "BackSpace"),
            ("BackSpace", "BackSpace"),
            ("tab", "Tab"),
            ("BackTab", "ISO_Left_Tab"),
            ("Space", "space"),
            ("del", "Delete"),
            ("ins", "Insert"),
            ("home", "Home"),
            ("END", "End"),
            ("PageUp", "Page_Up"),
            ("page-up", "Page_Up"),
            ("pgdn", "Page_Down"),
            ("ArrowUp", "Up"),
            ("arrow_down", "Down"),
            ("left", "Left"),
            ("RIGHT", "Right"),
            ("f1", "F1"),
            ("F12", "F12"),
            ("f24", "F24"),
            ("KP_Enter", "KP_Enter"),
            ("numpad5", "KP_5"),
            ("Control_L", "Control_L"),
            ("RightShift", "Shift_R"),
            ("Option", "alt"),
            ("Windows", "super"),
            ("Equals", "equal"),
            ("Backtick", "grave"),
            ("BracketLeft", "bracketleft"),
            ("A", "a"),
            ("9", "9"),
            // Unknown explicit X11 keysyms preserve their exact case.
            ("XF86AudioRaiseVolume", "XF86AudioRaiseVolume"),
            ("ISO_Level3_Shift", "ISO_Level3_Shift"),
            ("F0", "F0"),
            ("F25", "F25"),
        ] {
            assert_eq!(X11Driver::normalize_key(input), expected, "normalize_key({input:?})");
        }
    }

    #[test]
    fn xdotool_unknown_key_diagnostic_is_detected() {
        assert!(xdotool_reported_unknown_key(
            "(symbol) No such key name 'NOTAREALKEYSYM'. Ignoring it.\n"
        ));
        assert!(!xdotool_reported_unknown_key(""));
    }

    #[test]
    fn ascii_line_splitting_preserves_newlines() {
        assert_eq!(split_ascii_lines("hello"), vec!["hello"]);
        assert_eq!(split_ascii_lines("a\nb\tc"), vec!["a", "b\tc"]);
        assert_eq!(split_ascii_lines("a\r\nb\r\n"), vec!["a", "b", ""]);
        assert_eq!(split_ascii_lines("\n"), vec!["", ""]);
    }

    #[test]
    fn cap_bnd_detection_distinguishes_dropped_and_normal_environments() {
        assert!(cap_bnd_is_empty("CapEff:\t0000000000000000\nCapBnd:\t0000000000000000\n"));
        assert!(!cap_bnd_is_empty("CapEff:\t0000000000000000\nCapBnd:\t00000000800405fb\n"));
        assert!(!cap_bnd_is_empty("Name:\tvdesk\n"));
    }

    #[test]
    fn chromium_window_mode_detection_respects_explicit_geometry() {
        let args = |values: &[&str]| values.iter().map(OsString::from).collect::<Vec<_>>();
        assert!(!chromium_args_specify_window_mode(&args(&["https://example.com"])));
        assert!(chromium_args_specify_window_mode(&args(&["--window-size=800,600"])));
        assert!(chromium_args_specify_window_mode(&args(&["--start-maximized"])));
        assert!(chromium_args_specify_window_mode(&args(&["--kiosk"])));
        assert!(chromium_args_specify_window_mode(&args(&["--app=https://example.com"])));
    }

    #[test]
    fn stderr_summary_picks_last_non_empty_line() {
        assert_eq!(
            stderr_summary(
                b"Traceback:\n  File ...\nModuleNotFoundError: No module named 'pyatspi'\n\n"
            )
            .as_deref(),
            Some("ModuleNotFoundError: No module named 'pyatspi'")
        );
        assert_eq!(stderr_summary(b"   \n\t\n"), None);
    }
}
