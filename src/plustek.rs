//! Plustek X-series passport scanners (eMPIA bridge): the white lamp is a GPIO bit behind the camera's
//! vendor extension unit, and nothing in UVC turns it on. Register map from Plustek's Camera.dll (LampWhite).

use std::time::Duration;

#[cfg_attr(windows, path = "plustek/windows.rs")]
#[cfg_attr(target_os = "macos", path = "plustek/macos.rs")]
#[cfg_attr(target_os = "linux", path = "plustek/linux.rs")]
mod bus;

use bus::Bus;

const LAMP_REG: u16 = 0x0183;
const LAMP_WHITE: u8 = 0x02;
const LAMP_OTHER: u8 = 0x04;
const GPIO_REG: u16 = 0x0180;
const GPIO_OTHER_LAMP: u8 = 0x40;
const GPIO_BUZZER: u8 = 0x08;
/// A light sensor under the glass: 0x36/0x37 when covered (page or lid), 0x32/0x33 when light reaches it.
const SENSOR_REG: u16 = 0x0184;
const SENSOR_CLOSED: u8 = 0x04;
/// Plustek's own pause after the lamp comes on (Camera.ini, DelayTime-2M-LampOn).
pub const LAMP_SETTLE: Duration = Duration::from_millis(2000);

/// Register access is several requests long (mode, address, value), so handles must not interleave.
static BUS: std::sync::Mutex<()> = std::sync::Mutex::new(());

struct Handle(Bus);

impl Handle {
    fn open(id: &str) -> anyhow::Result<Self> {
        Bus::open(id).map(Self)
    }

    fn read(&self, addr: u16) -> anyhow::Result<u8> {
        let _bus = BUS.lock().unwrap_or_else(|e| e.into_inner());
        self.read_locked(addr)
    }

    /// The sequence Plustek uses: modes 3, 1, 2, then the address on selector 2, which then reads the value.
    fn read_locked(&self, addr: u16) -> anyhow::Result<u8> {
        for mode in [3u8, 1, 2] {
            self.0.set(1, &[mode])?;
        }
        self.0.set(2, &addr.to_le_bytes())?;
        let v = self.0.get(2)?;
        self.0.set(1, &[1])?;
        Ok(v)
    }

    fn update(&self, addr: u16, f: impl Fn(u8) -> u8) -> anyhow::Result<()> {
        let _bus = BUS.lock().unwrap_or_else(|e| e.into_inner());
        let before = self.read_locked(addr)?;
        let after = f(before);
        if after != before {
            // Mode 4, then address and value on selector 3.
            self.0.set(1, &[4])?;
            let [lo, hi] = addr.to_le_bytes();
            self.0.set(3, &[lo, hi, after, 0][..bus::WRITE_LEN])?;
            self.0.set(1, &[1])?;
        }
        tracing::debug!(
            addr = format!("{addr:04x}"),
            before = format!("{before:02x}"),
            after = format!("{after:02x}"),
            "scanner register"
        );
        Ok(())
    }
}

/// Exposure, where the camera API cannot set it.
#[cfg(target_os = "macos")]
pub fn set_iris(id: &str, value: i64) -> anyhow::Result<()> {
    Bus::open(id)?.set_iris(value)
}

/// When the lamp last went off: its light reaches the glass sensor.
static LAMP_OFF_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);
static LAMP_ON: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// The sensor keeps reading "light" for a moment after the lamp goes off.
const LAMP_AFTERGLOW: Duration = Duration::from_millis(2000);

/// True while the lamp is on or has just gone off: sensor readings then say nothing about the page.
pub fn lamp_blinds_sensor() -> bool {
    LAMP_ON.load(std::sync::atomic::Ordering::Relaxed)
        || LAMP_OFF_AT
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some_and(|at| at.elapsed() < LAMP_AFTERGLOW)
}

/// White lamp on (IR/UV off, as Plustek's LampWhite does) or off.
pub fn lamp(id: &str, on: bool) -> anyhow::Result<()> {
    // Marked before the register is touched, and "off" even if the write fails: a scan is over either way.
    LAMP_ON.store(on, std::sync::atomic::Ordering::Relaxed);
    if !on {
        *LAMP_OFF_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
    }
    let h = Handle::open(id)?;
    if on {
        h.update(GPIO_REG, |v| v & !GPIO_OTHER_LAMP)?;
        h.update(LAMP_REG, |v| (v | LAMP_WHITE) & !LAMP_OTHER)
    } else {
        h.update(LAMP_REG, |v| v & !LAMP_WHITE)
    }
}

/// The scanner's own "done" beep, as long as Plustek's software sounds it (Camera.ini, BuzzerDelay).
pub fn beep(id: &str) -> anyhow::Result<()> {
    let h = Handle::open(id)?;
    h.update(GPIO_REG, |v| v | GPIO_BUZZER)?;
    std::thread::sleep(Duration::from_millis(300));
    h.update(GPIO_REG, |v| v & !GPIO_BUZZER)
}

/// Whether the lamp can be reached; nothing is switched.
pub fn probe(id: &str) -> anyhow::Result<()> {
    Handle::open(id)?.read(LAMP_REG).map(|_| ())
}

/// The lid sensor, held open by whoever watches it.
pub struct Lid(Handle);

impl Lid {
    pub fn open(id: &str) -> anyhow::Result<Self> {
        Handle::open(id).map(Self)
    }

    /// The raw sensor byte.
    pub fn raw(&self) -> anyhow::Result<u8> {
        self.0.read(SENSOR_REG)
    }

    pub fn is_closed(raw: u8) -> bool {
        raw & SENSOR_CLOSED != 0
    }
}
