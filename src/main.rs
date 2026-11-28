use std::{
    os::unix::net::UnixStream,
    path::PathBuf,
    sync::Arc,
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow};
use ashpd::desktop::{
    CreateSessionOptions, PersistMode, Session,
    global_shortcuts::{BindShortcutsOptions, GlobalShortcuts, NewShortcut},
    remote_desktop::{
        ConnectToEISOptions, DeviceType, RemoteDesktop, SelectDevicesOptions, StartOptions,
    },
};
use futures::StreamExt;
use reis::{
    ei,
    event::{Connection as EiConnection, Device, DeviceCapability, EiEvent},
    tokio::EiConvertEventStream,
};
use tokio::{process::Command, sync::Mutex};
use xkbcommon::xkb;

const APP_ID: &str = "net.local.kdetyper";
const SHORTCUT_ID: &str = "type-clipboard";
const DEFAULT_TRIGGER: &str = "CTRL+ALT+SHIFT+v";
const DEFAULT_DELAY_MS: u64 = 5;

struct KeyboardState {
    connection: EiConnection,
    device: Option<Device>,
    keyboard: Option<ei::Keyboard>,
    keymap: Option<xkb::Keymap>,
    shift_keycode: Option<u32>,
    resumed: bool,
    sequence: u32,
}

impl KeyboardState {
    fn new(connection: EiConnection) -> Self {
        Self {
            connection,
            device: None,
            keyboard: None,
            keymap: None,
            shift_keycode: None,
            resumed: false,
            sequence: 0,
        }
    }

    fn set_device(&mut self, device: Device) -> Result<()> {
        let Some(keyboard) = device.interface::<ei::Keyboard>() else {
            return Ok(());
        };
        let Some(km) = device.keymap() else {
            return Ok(());
        };

        let xkb_ctx = xkb::Context::new(xkb::CONTEXT_NO_FLAGS);
        let cloned_fd = km.fd.try_clone().context("clone EIS keymap fd")?;
        let keymap = unsafe {
            xkb::Keymap::new_from_fd(
                &xkb_ctx,
                cloned_fd,
                km.size as usize,
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
        }
        .context("failed to compile XKB keymap from fd")?
        .ok_or_else(|| anyhow!("XKB keymap was null"))?;

        let shift_keycode = (keymap.min_keycode().raw()..=keymap.max_keycode().raw()).find(|&kc| {
            keymap
                .key_get_syms_by_level(xkb::Keycode::new(kc), 0, 0)
                .contains(&xkb::Keysym::Shift_L)
        });

        self.device = Some(device);
        self.keyboard = Some(keyboard);
        self.keymap = Some(keymap);
        self.shift_keycode = shift_keycode;
        Ok(())
    }

    fn lookup_key(&self, c: char) -> Option<(u32, bool)> {
        let keymap = self.keymap.as_ref()?;
        let keysym = match c {
            '\n' | '\r' => xkb::Keysym::Return,
            '\t' => xkb::Keysym::Tab,
            _ => xkb::Keysym::from_char(c),
        };
        if keysym == xkb::Keysym::NoSymbol {
            return None;
        }

        for kc in keymap.min_keycode().raw()..=keymap.max_keycode().raw() {
            for level in 0..=1 {
                let syms = keymap.key_get_syms_by_level(xkb::Keycode::new(kc), 0, level);
                if syms.contains(&keysym) {
                    return Some((kc, level == 1));
                }
            }
        }
        None
    }
}

fn now_micros() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(1)
}

async fn type_text(state: &Arc<Mutex<KeyboardState>>, text: &str, delay: Duration) -> Result<()> {
    let keys_to_send: Vec<(u32, bool)> = {
        let guard = state.lock().await;
        if guard.device.is_none() || guard.keyboard.is_none() || guard.keymap.is_none() {
            return Err(anyhow!("EIS keyboard device is not ready yet"));
        }
        if !guard.resumed {
            return Err(anyhow!("EIS keyboard device is currently paused"));
        }
        let mut out = Vec::with_capacity(text.len());
        for c in text.chars() {
            if let Some(pair) = guard.lookup_key(c) {
                out.push(pair);
            } else {
                eprintln!("Skipping unmapped character: {:?}", c);
            }
        }
        out
    };

    if keys_to_send.is_empty() {
        return Ok(());
    }

    {
        let mut guard = state.lock().await;
        let serial = guard.connection.serial();
        let seq = guard.sequence;
        guard.sequence = guard.sequence.wrapping_add(1);
        let device = guard.device.as_ref().unwrap();
        device.device().start_emulating(seq, serial);
        guard.connection.flush().context("flush start_emulating")?;
    }

    for (keycode, need_shift) in keys_to_send {
        {
            let guard = state.lock().await;
            let keyboard = guard.keyboard.as_ref().unwrap();
            let device = guard.device.as_ref().unwrap();
            let serial = guard.connection.serial();

            if need_shift {
                if let Some(shift_kc) = guard.shift_keycode {
                    keyboard.key(shift_kc - 8, ei::keyboard::KeyState::Press);
                }
            }
            keyboard.key(keycode - 8, ei::keyboard::KeyState::Press);
            device.device().frame(serial, now_micros());
            keyboard.key(keycode - 8, ei::keyboard::KeyState::Released);
            if need_shift {
                if let Some(shift_kc) = guard.shift_keycode {
                    keyboard.key(shift_kc - 8, ei::keyboard::KeyState::Released);
                }
            }
            device.device().frame(serial, now_micros());
            guard.connection.flush().context("flush key event")?;
        }
        if !delay.is_zero() {
            tokio::time::sleep(delay).await;
        }
    }

    {
        let guard = state.lock().await;
        let serial = guard.connection.serial();
        let device = guard.device.as_ref().unwrap();
        device.device().stop_emulating(serial);
        guard.connection.flush().context("flush stop_emulating")?;
    }

    Ok(())
}

fn restore_token_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))?;
    Some(base.join("kdetyper").join("restore_token"))
}

fn load_restore_token() -> Option<String> {
    let path = restore_token_path()?;
    let token = std::fs::read_to_string(path).ok()?;
    let trimmed = token.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn save_restore_token(token: &str) {
    let Some(path) = restore_token_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Err(e) = std::fs::write(&path, token) {
        eprintln!("Warning: failed to save restore_token to {:?}: {}", path, e);
    }
}

async fn connect_eis() -> Result<(
    RemoteDesktop,
    Session<RemoteDesktop>,
    EiConnection,
    EiConvertEventStream,
)> {
    let remote_desktop = RemoteDesktop::new().await?;
    let session = remote_desktop
        .create_session(CreateSessionOptions::default())
        .await?;

    let saved_token = load_restore_token();
    let select_opts = SelectDevicesOptions::default()
        .set_devices(DeviceType::KEYBOARD)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(saved_token.as_deref());

    remote_desktop
        .select_devices(&session, select_opts)
        .await?
        .response()?;

    let selected = remote_desktop
        .start(&session, None, StartOptions::default())
        .await?
        .response()?;

    if let Some(new_token) = selected.restore_token() {
        save_restore_token(new_token);
    }

    let fd = remote_desktop
        .connect_to_eis(&session, ConnectToEISOptions::default())
        .await?;
    let stream = UnixStream::from(fd);
    let context = ei::Context::new(stream).context("create ei::Context")?;
    let (connection, event_stream) = context
        .handshake_tokio("kdetyper", ei::handshake::ContextType::Sender)
        .await
        .context("EIS handshake failed")?;

    Ok((remote_desktop, session, connection, event_stream))
}

async fn read_clipboard() -> Result<Option<String>> {
    let output = Command::new("wl-paste")
        .arg("--no-newline")
        .output()
        .await
        .context("failed to run wl-paste")?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        if stderr.contains("Nothing is copied") || stderr.contains("No selection") {
            return Ok(None);
        }
        return Err(anyhow!("wl-paste failed: {}", stderr.trim()));
    }

    let text = String::from_utf8(output.stdout).context("clipboard is not valid UTF-8")?;
    if text.is_empty() {
        Ok(None)
    } else {
        Ok(Some(text))
    }
}

fn parse_delay_ms() -> u64 {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if (arg == "-d" || arg == "--delay")
            && let Some(val) = args.next()
            && let Ok(ms) = val.parse::<u64>()
        {
            return ms;
        }
    }
    std::env::var("KDETYPER_DELAY_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .unwrap_or(DEFAULT_DELAY_MS)
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let delay = Duration::from_millis(parse_delay_ms());

    ashpd::register_host_app(APP_ID.try_into()?)
        .await
        .context("register host app_id with xdg-desktop-portal")?;

    println!("Connecting to RemoteDesktop portal (EIS)...");
    let (_rd_proxy, _rd_session, ei_conn, mut ei_events) = connect_eis().await?;
    let kbd_state = Arc::new(Mutex::new(KeyboardState::new(ei_conn)));

    println!("Registering GlobalShortcuts portal shortcut ({DEFAULT_TRIGGER})...");
    let gs = GlobalShortcuts::new().await?;
    let gs_session = gs.create_session(CreateSessionOptions::default()).await?;

    let shortcut = NewShortcut::new(SHORTCUT_ID, "Type clipboard contents")
        .preferred_trigger(DEFAULT_TRIGGER);
    let bound = gs
        .bind_shortcuts(
            &gs_session,
            &[shortcut],
            None,
            BindShortcutsOptions::default(),
        )
        .await?
        .response()?;

    for s in bound.shortcuts() {
        println!(
            "Bound shortcut '{}' ({}): {}",
            s.id(),
            s.description(),
            s.trigger_description()
        );
    }

    let mut activated_stream = gs.receive_activated().await?;
    println!("kdetyper ready.");

    loop {
        tokio::select! {
            maybe_ei = ei_events.next() => {
                match maybe_ei {
                    Some(Ok(event)) => match event {
                        EiEvent::SeatAdded(evt) => {
                            evt.seat.bind_capabilities(DeviceCapability::Keyboard.into());
                            let guard = kbd_state.lock().await;
                            let _ = guard.connection.flush();
                        }
                        EiEvent::DeviceAdded(evt) => {
                            let mut guard = kbd_state.lock().await;
                            if let Err(e) = guard.set_device(evt.device) {
                                eprintln!("Failed to initialize EIS keyboard device: {e}");
                            }
                        }
                        EiEvent::DeviceResumed(_) => {
                            let mut guard = kbd_state.lock().await;
                            guard.resumed = true;
                        }
                        EiEvent::DevicePaused(_) => {
                            let mut guard = kbd_state.lock().await;
                            guard.resumed = false;
                        }
                        EiEvent::Disconnected(evt) => {
                            return Err(anyhow!("EIS disconnected: {:?}", evt.reason));
                        }
                        _ => {}
                    },
                    Some(Err(e)) => return Err(anyhow!("EIS stream error: {e}")),
                    None => return Err(anyhow!("EIS event stream ended")),
                }
            }
            maybe_act = activated_stream.next() => {
                match maybe_act {
                    Some(act) => {
                        if act.shortcut_id() == SHORTCUT_ID {
                            match read_clipboard().await {
                                Ok(Some(text)) => {
                                    if let Err(e) = type_text(&kbd_state, &text, delay).await {
                                        eprintln!("Failed to type clipboard: {e}");
                                    }
                                }
                                Ok(None) => {}
                                Err(e) => eprintln!("Failed to read clipboard: {e}"),
                            }
                        }
                    }
                    None => return Err(anyhow!("GlobalShortcuts Activated stream ended")),
                }
            }
        }
    }
}
