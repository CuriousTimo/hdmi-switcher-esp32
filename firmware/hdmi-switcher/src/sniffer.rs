//! I2C bus sniffer on core 1.
//!
//! A tight loop reads the GPIO input register with interrupts masked (level <= 3)
//! and decodes START / repeated START / byte + ACK / STOP into a ring buffer;
//! core 0 takes the events with [`pop`]. Listen only: both pins are inputs
//! without pull-ups and are never driven.
//!
//! The loop and everything it calls sit in IRAM and never touch flash.
//!
//! Flash operations: ESP-IDF stops the other core with a *task* on it (`esp_ipc_call_nonblocking`
//! -> `spi_flash_op_block_func`), which can never run here (interrupts masked, no task switch).
//! The linker wraps the IPC calls (`.cargo/config.toml`, `--wrap`): a call for core 1 becomes a
//! request the loop picks up when the bus is quiet between two samples, runs itself, and then
//! picks up the bus again (a transaction cut by it is marked partial). The loop stands still for
//! the length of the flash operation.

use core::ffi::c_void;
use core::ptr::{addr_of_mut, null_mut, read_volatile};
use core::sync::atomic::{AtomicU32, Ordering};

use esp_idf_svc::sys;

pub const EV_START: u32 = 1;
pub const EV_RSTART: u32 = 2;
pub const EV_BYTE: u32 = 3;
pub const EV_STOP: u32 = 4;
pub const EV_PARTIAL: u32 = 5;

const GPIO_IN_REG: *const u32 = 0x3FF4_403C as *const u32; // ESP32 DR_REG_GPIO_BASE + 0x3c

const RB_N: usize = 8192; // power of two: ~290 ms of bus traffic
static mut RB: [u32; RB_N] = [0; RB_N];
static HEAD: AtomicU32 = AtomicU32::new(0); // written by core 1 only
static TAIL: AtomicU32 = AtomicU32::new(0); // written by core 0 only

// Counters, each written by core 1 only (plain load + store, no RMW).
static DROP: AtomicU32 = AtomicU32::new(0);
static GLITCH: AtomicU32 = AtomicU32::new(0);
static BYTES: AtomicU32 = AtomicU32::new(0);
static MAXFILL: AtomicU32 = AtomicU32::new(0);

static STALLS: AtomicU32 = AtomicU32::new(0);

static SDA_M: AtomicU32 = AtomicU32::new(0);

// IPC for core 1, served by the loop: IPC_FUNC != 0 is a request; the loop clears it when it
// starts the function and bumps IPC_DONE when the function returned.
static IPC_FUNC: AtomicU32 = AtomicU32::new(0);
static IPC_ARG: AtomicU32 = AtomicU32::new(0);
static IPC_DONE: AtomicU32 = AtomicU32::new(0);
static RUNNING: core::sync::atomic::AtomicBool = core::sync::atomic::AtomicBool::new(false);
static SCL_M: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy, Debug, Default)]
pub struct Stats {
    /// events lost because the ring was full
    pub drop: u32,
    /// SDA and SCL changed between two samples
    pub glitch: u32,
    pub bytes: u32,
    /// highest ring fill seen
    pub maxfill: u32,
    /// times the loop stood still for a flash operation (IPC)
    pub stalls: u32,
}

#[inline(always)]
fn bump(c: &AtomicU32) {
    c.store(c.load(Ordering::Relaxed).wrapping_add(1), Ordering::Relaxed);
}

#[inline(always)]
fn push(ev: u32) {
    let h = HEAD.load(Ordering::Relaxed);
    let fill = h.wrapping_sub(TAIL.load(Ordering::Acquire));
    if fill as usize >= RB_N {
        bump(&DROP);
        return;
    }
    if fill > MAXFILL.load(Ordering::Relaxed) {
        MAXFILL.store(fill, Ordering::Relaxed);
    }
    // SAFETY: single producer; the slot is free (fill < RB_N); index masked.
    unsafe { *(addr_of_mut!(RB) as *mut u32).add(h as usize & (RB_N - 1)) = ev };
    HEAD.store(h.wrapping_add(1), Ordering::Release);
}

/// Run the requested IPC function (on this core, in the sniff task). IRAM: it may run while the
/// flash cache is being switched off.
#[unsafe(link_section = ".iram1.sniffipc")]
#[inline(never)]
fn serve_ipc() {
    let f = IPC_FUNC.load(Ordering::Acquire);
    let arg = IPC_ARG.load(Ordering::Relaxed);
    IPC_FUNC.store(0, Ordering::Release);
    // SAFETY: f is an esp_ipc_func_t handed to the wrapped IPC call.
    let f: unsafe extern "C" fn(*mut c_void) = unsafe { core::mem::transmute(f as usize) };
    unsafe { f(arg as usize as *mut c_void) };
    IPC_DONE.store(IPC_DONE.load(Ordering::Relaxed).wrapping_add(1), Ordering::Release);
    bump(&STALLS);
}

#[unsafe(link_section = ".iram1.sniff")]
#[inline(never)]
unsafe extern "C" fn sniff_task(_: *mut c_void) {
    // Mask interrupts up to level 3 on this core for good (as portDISABLE_INTERRUPTS).
    // SAFETY: nothing else needs this core; levels 4+ (IPC stall for flash writes) stay on.
    unsafe { core::arch::asm!("rsil {0}, 3", out(reg) _) };
    let sda = SDA_M.load(Ordering::Relaxed);
    let scl = SCL_M.load(Ordering::Relaxed);
    let both = sda | scl;
    // SAFETY: GPIO_IN_REG is a readable peripheral register.
    let mut prev = unsafe { read_volatile(GPIO_IN_REG) };
    let mut in_tx = false;
    let mut bit: u32 = 0;
    let mut sh: u32 = 0;
    loop {
        let cur = unsafe { read_volatile(GPIO_IN_REG) };
        let ch = (cur ^ prev) & both;
        if ch == 0 {
            if IPC_FUNC.load(Ordering::Relaxed) != 0 {
                serve_ipc();
                // The bus went on without us: drop the transaction in progress, wait for a START.
                if in_tx {
                    push((EV_PARTIAL << 24) | bit.max(2));
                    push(EV_STOP << 24);
                }
                in_tx = false;
                bit = 0;
                sh = 0;
                prev = unsafe { read_volatile(GPIO_IN_REG) };
            }
            continue;
        }
        if ch == both {
            bump(&GLITCH);
        }
        if ch & scl != 0 {
            if cur & scl != 0 && in_tx {
                // SCL rising: sample SDA
                sh = (sh << 1) | (cur & sda != 0) as u32;
                bit += 1;
                if bit == 9 {
                    push((EV_BYTE << 24) | ((sh >> 1) & 0xFF) | ((sh & 1) << 8));
                    bump(&BYTES);
                    bit = 0;
                    sh = 0;
                }
            }
        } else if cur & scl != 0 {
            // SDA moved while SCL is high. The SCL edge just before a STOP or
            // repeated START counts as bit 1: that is normal, not a partial byte.
            if cur & sda == 0 {
                if in_tx && bit > 1 {
                    push((EV_PARTIAL << 24) | bit);
                }
                push((if in_tx { EV_RSTART } else { EV_START }) << 24);
                in_tx = true;
            } else {
                if in_tx {
                    if bit > 1 {
                        push((EV_PARTIAL << 24) | bit);
                    }
                    push(EV_STOP << 24);
                }
                in_tx = false;
            }
            bit = 0;
            sh = 0;
        }
        prev = cur;
    }
}

/// Start the sniff task on core 1. Call from core 0 after every driver that
/// allocates interrupts is set up: from here on core 1 takes no interrupts.
pub fn start(sda_pin: u32, scl_pin: u32) {
    SDA_M.store(1 << sda_pin, Ordering::Relaxed);
    SCL_M.store(1 << scl_pin, Ordering::Relaxed);
    let cfg = sys::gpio_config_t {
        pin_bit_mask: (1u64 << sda_pin) | (1u64 << scl_pin),
        mode: sys::gpio_mode_t_GPIO_MODE_INPUT,
        pull_up_en: sys::gpio_pullup_t_GPIO_PULLUP_DISABLE,
        pull_down_en: sys::gpio_pulldown_t_GPIO_PULLDOWN_DISABLE,
        intr_type: sys::gpio_int_type_t_GPIO_INTR_DISABLE,
        ..Default::default()
    };
    // SAFETY: plain driver calls with valid arguments.
    unsafe {
        sys::esp!(sys::gpio_config(&cfg)).expect("gpio_config");
        let ok = sys::xTaskCreatePinnedToCore(
            Some(sniff_task),
            c"sniff".as_ptr(),
            4096,
            null_mut(),
            (sys::configMAX_PRIORITIES - 1) as u32,
            null_mut(),
            1,
        );
        assert!(ok == 1, "sniff task not created");
    }
    RUNNING.store(true, Ordering::Release);
}

/// Take one event (`(type << 24) | payload`), or `None` when the ring is empty.
pub fn pop() -> Option<u32> {
    let t = TAIL.load(Ordering::Relaxed);
    if t == HEAD.load(Ordering::Acquire) {
        return None;
    }
    // SAFETY: single consumer; the slot was published by HEAD's Release store.
    let ev = unsafe { *(addr_of_mut!(RB) as *const u32).add(t as usize & (RB_N - 1)) };
    TAIL.store(t.wrapping_add(1), Ordering::Release);
    Some(ev)
}

pub fn stats() -> Stats {
    Stats {
        drop: DROP.load(Ordering::Relaxed),
        glitch: GLITCH.load(Ordering::Relaxed),
        bytes: BYTES.load(Ordering::Relaxed),
        maxfill: MAXFILL.load(Ordering::Relaxed),
        stalls: STALLS.load(Ordering::Relaxed),
    }
}

// ---------------------------------------------------------------- IPC wrappers (see top)
unsafe extern "C" {
    fn __real_esp_ipc_call_nonblocking(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t;
    fn __real_esp_ipc_call(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t;
    fn __real_esp_ipc_call_blocking(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t;
}

/// Hand `func` to the loop; false when another request is still waiting.
#[unsafe(link_section = ".iram1.sniffipc")]
fn request(func: sys::esp_ipc_func_t, arg: *mut c_void) -> bool {
    let Some(f) = func else { return false };
    if IPC_FUNC.load(Ordering::Acquire) != 0 {
        return false;
    }
    IPC_ARG.store(arg as usize as u32, Ordering::Relaxed);
    IPC_FUNC.store(f as usize as u32, Ordering::Release);
    true
}

#[inline(always)]
fn for_loop(cpu: u32) -> bool {
    cpu == 1 && RUNNING.load(Ordering::Acquire)
}

/// As esp_ipc_call_nonblocking: ESP_OK once handed over, else ESP_ERR_INVALID_STATE (busy).
#[unsafe(no_mangle)]
#[unsafe(link_section = ".iram1.sniffipc")]
pub unsafe extern "C" fn __wrap_esp_ipc_call_nonblocking(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t {
    if !for_loop(cpu) {
        return unsafe { __real_esp_ipc_call_nonblocking(cpu, func, arg) };
    }
    if request(func, arg) { sys::ESP_OK } else { sys::ESP_ERR_INVALID_STATE }
}

/// As esp_ipc_call: returns once `func` has started.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_esp_ipc_call(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t {
    if !for_loop(cpu) {
        return unsafe { __real_esp_ipc_call(cpu, func, arg) };
    }
    while !request(func, arg) {
        core::hint::spin_loop();
    }
    while IPC_FUNC.load(Ordering::Acquire) != 0 {
        core::hint::spin_loop();
    }
    sys::ESP_OK
}

/// As esp_ipc_call_blocking: returns once `func` has returned.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn __wrap_esp_ipc_call_blocking(cpu: u32, func: sys::esp_ipc_func_t, arg: *mut c_void) -> sys::esp_err_t {
    if !for_loop(cpu) {
        return unsafe { __real_esp_ipc_call_blocking(cpu, func, arg) };
    }
    let mut done;
    loop {
        done = IPC_DONE.load(Ordering::Acquire);
        if request(func, arg) {
            break;
        }
        core::hint::spin_loop();
    }
    while IPC_FUNC.load(Ordering::Acquire) != 0 || IPC_DONE.load(Ordering::Acquire) == done {
        core::hint::spin_loop();
    }
    sys::ESP_OK
}
