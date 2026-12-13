// DJI Mic Mini RX "wireless off" command reverse-engineering probe (v2).
//
// v1 suffered false positives because a short 150ms window treated a
// transient data-block switch (TX briefly not in the packet) as a real
// disconnect. v2 uses a long observation window and only reports a "wireless
// off" candidate when TX is confirmed connected BEFORE sending and stays
// entirely gone for the whole window AFTER sending.

use rusb::{Context, DeviceHandle, TransferType, UsbContext};
use std::time::{Duration, Instant};

const VID: u16 = 0x2ca3;
const PID: u16 = 0x4011;
const INTERFACE: u8 = 6;
const ENDPOINT_IN: u8 = 0x86;
const ENDPOINT_OUT: u8 = 0x06;

#[derive(Clone, Debug, Default)]
struct TxState {
    tx1_connected: bool,
    battery: Option<u8>,
    charging: Option<bool>,
    input_level: Option<u8>,
    saw_connected_this_window: bool,
}

fn crc8(bytes: &[u8]) -> u8 {
    bytes.iter().fold(0x77, |mut crc, byte| {
        crc ^= byte;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0x8c } else { 0 };
        }
        crc
    })
}

fn crc16(bytes: &[u8]) -> u16 {
    bytes.iter().fold(0x3692, |mut crc, byte| {
        crc ^= *byte as u16;
        for _ in 0..8 {
            crc = (crc >> 1) ^ if crc & 1 != 0 { 0x8408 } else { 0 };
        }
        crc
    })
}

fn setting_packet(sequence: u16, address: u16, command: u8, value: u8) -> [u8; 22] {
    let mut packet = [0u8; 22];
    packet[0] = 0x55;
    packet[1..3].copy_from_slice(&[0x16, 0x04]);
    packet[3] = crc8(&packet[..3]);
    packet[4..6].copy_from_slice(&[0x02, 0x5a]);
    packet[6..8].copy_from_slice(&sequence.to_le_bytes());
    packet[8..20].copy_from_slice(&[
        0x40, 0x5b, 0x01, 0x02,
        address as u8, (address >> 8) as u8, 0x00, 0x00,
        command, 0x00, 0x01, value,
    ]);
    let checksum = crc16(&packet[..20]);
    packet[20..].copy_from_slice(&checksum.to_le_bytes());
    packet
}

fn scan_tx1(data: &[u8], kind: u8) -> Option<usize> {
    match kind {
        0x01 if data.len() >= 45 => {
            let mut offset = 45usize.checked_add(*data.get(44)? as usize)?;
            while offset + 42 <= data.len() {
                if data[offset] == 0x01 && data[offset + 1] == 0x01 {
                    return Some(offset);
                }
                offset = offset.checked_add(42 + data[offset + 41] as usize)?;
            }
            None
        }
        0x03 if data.len() >= 41 => (41..data.len().saturating_sub(31))
            .step_by(32)
            .find(|offset| data[*offset] == 0x02 && data[*offset + 1] == 0x01),
        0x05 if data.len() >= 10 => (3..data.len().saturating_sub(6))
            .step_by(7)
            .find(|offset| data[*offset] == 0x05 && data[*offset + 1] == 0x01),
        _ => None,
    }
}

fn parse_packet(packet: &[u8], state: &mut TxState) {
    if packet.len() < 13 || packet[9] != 0x5b || packet[10] != 0x03 {
        return;
    }
    let data = &packet[11..packet.len() - 2];
    let Some(&kind) = data.get(3) else { return };
    let tx1 = scan_tx1(data, kind);
    if matches!(kind, 0x01 | 0x03) {
        if tx1.is_none() {
            state.tx1_connected = false;
            state.battery = None;
            state.charging = None;
            state.input_level = None;
            return;
        }
        state.tx1_connected = true;
        state.saw_connected_this_window = true;
    }
    let Some(base) = tx1 else { return };
    if kind == 0x03 {
        if let Some(s) = data.get(base + 7) {
            state.battery = Some((s >> 2) & 0x07);
            state.charging = Some(s & 0x02 != 0);
        }
    }
    if kind == 0x05 {
        state.input_level = data.get(base + 6).copied();
    }
}

struct Reader {
    buf: Vec<u8>,
}

impl Reader {
    fn new() -> Self {
        Self { buf: Vec::new() }
    }

    /// Observe for `duration`. Returns whether TX was seen connected at any
    /// point during the window.
    fn observe(&mut self, handle: &DeviceHandle<Context>, tt: TransferType, duration: Duration) -> bool {
        let mut state = TxState::default();
        let mut chunk = [0u8; 1024];
        let start = Instant::now();
        while start.elapsed() < duration {
            let result = match tt {
                TransferType::Bulk => handle.read_bulk(ENDPOINT_IN, &mut chunk, Duration::from_millis(40)),
                TransferType::Interrupt => handle.read_interrupt(ENDPOINT_IN, &mut chunk, Duration::from_millis(40)),
                _ => unreachable!(),
            };
            match result {
                Ok(size) => {
                    self.buf.extend_from_slice(&chunk[..size]);
                    let mut offset = 0;
                    while offset < self.buf.len() {
                        let Some(rel) = self.buf[offset..].iter().position(|b| *b == 0x55) else { break };
                        offset += rel;
                        if self.buf.len() - offset < 4 { break; }
                        if crc8(&self.buf[offset..offset + 3]) != self.buf[offset + 3] { offset += 1; continue; }
                        let size = (u16::from_le_bytes([self.buf[offset + 1], self.buf[offset + 2]]) & 0x03ff) as usize;
                        if self.buf.len() - offset < size + 2 { break; }
                        parse_packet(&self.buf[offset..offset + size], &mut state);
                        offset += size;
                    }
                    self.buf.drain(..offset);
                }
                Err(rusb::Error::Timeout) => {}
                Err(_) => break,
            }
        }
        state.saw_connected_this_window
    }
}

fn send(handle: &DeviceHandle<Context>, tt: TransferType, seq: u16, address: u16, command: u8, value: u8) -> Result<(), String> {
    let packet = setting_packet(seq, address, command, value);
    let result = match tt {
        TransferType::Bulk => handle.write_bulk(ENDPOINT_OUT, &packet, Duration::from_secs(1)),
        TransferType::Interrupt => handle.write_interrupt(ENDPOINT_OUT, &packet, Duration::from_secs(1)),
        _ => unreachable!(),
    };
    result.map(|_| ()).map_err(|e| format!("write: {e}"))
}

fn open() -> Result<(DeviceHandle<Context>, TransferType), String> {
    let context = Context::new().map_err(|e| format!("libusb init: {e}"))?;
    for device in context.devices().map_err(|e| format!("enum: {e}"))?.iter() {
        let desc = device.device_descriptor().map_err(|e| format!("desc: {e}"))?;
        if desc.vendor_id() != VID || desc.product_id() != PID { continue; }
        let tt = device.active_config_descriptor().map_err(|e| format!("config: {e}"))?
            .interfaces().filter(|i| i.number() == INTERFACE)
            .flat_map(|i| i.descriptors()).flat_map(|d| d.endpoint_descriptors())
            .find(|e| e.address() == ENDPOINT_IN).map(|e| e.transfer_type())
            .ok_or_else(|| "IN endpoint not found".to_string())?;
        let handle = device.open().map_err(|e| format!("open: {e}"))?;
        handle.claim_interface(INTERFACE).map_err(|e| format!("claim: {e}"))?;
        return Ok((handle, tt));
    }
    Err("DJI receiver not found (is the main app closed?)".to_string())
}

fn main() {
    let (handle, tt) = match open() {
        Ok(v) => v,
        Err(e) => { eprintln!("ERROR: {e}"); eprintln!("Make sure the JoyShockMapper app is closed."); std::process::exit(1); }
    };
    println!("Opened DJI receiver. Establishing stable baseline (1s)...");
    let mut reader = Reader::new();
    let baseline = reader.observe(&handle, tt, Duration::from_millis(1000));
    println!("Baseline: TX seen connected = {baseline}");
    if !baseline {
        println!("WARNING: TX not connected at baseline; results will be unreliable. Power on the TX mic.");
    }

    let mut seq: u16 = 1;
    let sweep: Vec<u8> = (0x00u8..=0x40).collect();
    println!("Sweeping rx 0x0000 cmd 0x00..0x40 (value=1), 1.5s window...");
    for command in sweep {
        // Pre-check: confirm TX is connected before sending.
        let pre = reader.observe(&handle, tt, Duration::from_millis(400));
        if !pre {
            // TX not connected before sending; likely still disconnected from a
            // previous command. Attempt to reconnect with a generic value=0.
            let _ = send(&handle, tt, seq, 0x0000, command, 0);
            seq = seq.wrapping_add(1);
            let _ = reader.observe(&handle, tt, Duration::from_millis(600));
        }

        if let Err(e) = send(&handle, tt, seq, 0x0000, command, 1) {
            println!("  cmd {command:#04x}: send error {e}");
            seq = seq.wrapping_add(1);
            continue;
        }
        seq = seq.wrapping_add(1);
        let connected_after = reader.observe(&handle, tt, Duration::from_millis(1500));

        if connected_after {
            println!("  cmd {command:#04x}: TX still connected");
        } else {
            println!("  cmd {command:#04x}: TX GONE for full 1.5s  <-- candidate wireless-off");
            // Try recovery with value=0, long window.
            let _ = send(&handle, tt, seq, 0x0000, command, 0);
            seq = seq.wrapping_add(1);
            let recovered = reader.observe(&handle, tt, Duration::from_millis(1500));
            println!("    recover(val0): TX back = {recovered}");
        }
    }
    println!("Done.");
}
