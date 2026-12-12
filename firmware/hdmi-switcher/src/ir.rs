//! IR out: the switch's own NEC codes, sent straight onto the OUT line of its IR receiver.
//!
//! That line carries the demodulated signal (no 38 kHz carrier), active low. The pin is open-drain
//! and only ever pulls low, so the real receiver and the remote keep working.
//! RMT does the timing: level 1 = mark, inverted on the pin = pulled low; idle = released.
//!
//! Bit order: the codes below (the values that switch it from an IR blaster), sent MSB first.
//! Checked on the switch: MSB first switches; the same code LSB first is ignored.

use core::ptr::null_mut;

use esp_idf_svc::sys;

/// Port 1-7 codes, then on/off.
pub const PORT_CODES: [u32; 7] = [
    0x01FE_A05F, 0x01FE_E01F, 0x01FE_10EF, 0x01FE_906F, 0x01FE_D827, 0x01FE_58A7, 0x01FE_7887,
];
pub const ON_OFF: u32 = 0x01FE_48B7;

// NEC timing in µs (RMT at 1 MHz).
const LEAD_MARK: u32 = 9000;
const LEAD_SPACE: u32 = 4500;
const BIT_MARK: u32 = 560;
const ZERO_SPACE: u32 = 560;
const ONE_SPACE: u32 = 1690;

pub struct Ir {
    chan: sys::rmt_channel_handle_t,
    enc: sys::rmt_encoder_handle_t,
}

// SAFETY: the handles are used from one thread at a time (Ir is moved into the control worker).
unsafe impl Send for Ir {}

fn symbol(mark: u32, space: u32) -> sys::rmt_symbol_word_t {
    // duration0:15 level0:1 duration1:15 level1:1
    sys::rmt_symbol_word_t { val: mark | (1 << 15) | (space << 16) }
}

impl Ir {
    /// Call on core 0: the RMT interrupt lands on the calling core.
    pub fn new(pin: i32) -> Result<Self, sys::EspError> {
        let mut cfg = sys::rmt_tx_channel_config_t {
            gpio_num: pin,
            clk_src: sys::soc_periph_rmt_clk_src_t_RMT_CLK_SRC_DEFAULT,
            resolution_hz: 1_000_000,
            mem_block_symbols: 64,
            trans_queue_depth: 2,
            ..Default::default()
        };
        cfg.flags.set_invert_out(1);
        cfg.flags.set_io_od_mode(1);
        let mut chan: sys::rmt_channel_handle_t = null_mut();
        let mut enc: sys::rmt_encoder_handle_t = null_mut();
        let enc_cfg = sys::rmt_copy_encoder_config_t::default();
        // SAFETY: valid config structs and out-pointers.
        unsafe {
            sys::esp!(sys::rmt_new_tx_channel(&cfg, &mut chan))?;
            sys::esp!(sys::rmt_new_copy_encoder(&enc_cfg, &mut enc))?;
            sys::esp!(sys::rmt_enable(chan))?;
        }
        Ok(Ir { chan, enc })
    }

    /// One NEC frame (~68 ms); returns when it is out.
    pub fn send(&mut self, code: u32) -> Result<(), sys::EspError> {
        let mut syms = [sys::rmt_symbol_word_t { val: 0 }; 34];
        syms[0] = symbol(LEAD_MARK, LEAD_SPACE);
        for i in 0..32 {
            let one = code & (1 << (31 - i)) != 0;
            syms[1 + i] = symbol(BIT_MARK, if one { ONE_SPACE } else { ZERO_SPACE });
        }
        syms[33] = symbol(BIT_MARK, ZERO_SPACE);
        let mut tx = sys::rmt_transmit_config_t::default();
        tx.flags.set_eot_level(0);
        // SAFETY: the buffer lives until rmt_tx_wait_all_done returns.
        unsafe {
            sys::esp!(sys::rmt_transmit(
                self.chan,
                self.enc,
                syms.as_ptr() as *const _,
                core::mem::size_of_val(&syms),
                &tx,
            ))?;
            sys::esp!(sys::rmt_tx_wait_all_done(self.chan, 200))?;
        }
        Ok(())
    }
}
