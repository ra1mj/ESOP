#![allow(dead_code)]
//! Deterministic EtherCAT wire simulator for host tests and HIL scaffolding.
//!
//! The simulator models the port boundary only. It echoes submitted frames,
//! rewrites every datagram working counter, and exposes explicit controls for
//! link loss, dropped responses, injected frames, and virtual time. It does
//! not pretend to be a complete ESC or PDO device model.

use esop_ethercat_core::wire::{
    DatagramHeader, ETHERCAT_FRAME_HEADER_LEN, ETHERNET_HEADER_LEN, FrameView,
    MAX_ETHERNET_FRAME_LEN, WORKING_COUNTER_LEN,
};
use esop_ethercat_core::{
    DmaTxHandle, EthercatDmaTxPort, EthercatPort, LinkState, PortError, RxPoll,
};
use esop_lifecycle_guard::LifecycleGuard;
use esop_profile_cia402::{
    CONTROLWORD_DISABLE_VOLTAGE, CONTROLWORD_QUICK_STOP, Cia402MotionGate, Cia402PdoCommand,
    Cia402PdoError, Cia402PdoField, Cia402PdoInputs, Cia402PdoMap, Cia402Target, DriveState,
    OperatingMode,
};

/// Deterministic one-drive CiA 402 model for host-side cyclic integration.
/// It uses the production PDO adapter and keeps its process image inline.
#[derive(Debug)]
pub struct Cia402DriveSimulator {
    map: Cia402PdoMap,
    image: [u8; 64],
    statusword: u16,
    error_code: u16,
}

impl Cia402DriveSimulator {
    pub const fn new(map: Cia402PdoMap) -> Self {
        Self {
            map,
            image: [0; 64],
            statusword: 0x0027,
            error_code: 0,
        }
    }

    pub const fn map(&self) -> Cia402PdoMap {
        self.map
    }

    /// Return the current unified Domain image for Frame Plan/Domain tests.
    /// Mutation remains available only through the typed cycle methods.
    pub fn process_image(&self) -> &[u8] {
        &self.image
    }

    pub fn read_inputs(&self, mode: OperatingMode) -> Result<Cia402PdoInputs, Cia402PdoError> {
        self.map.read_inputs_for(&self.image, mode)
    }

    pub const fn statusword(&self) -> u16 {
        self.statusword
    }

    pub const fn error_code(&self) -> u16 {
        self.error_code
    }

    pub fn set_statusword(&mut self, statusword: u16) {
        self.statusword = statusword;
    }

    pub fn set_error_code(&mut self, error_code: u16) {
        self.error_code = error_code;
    }

    pub fn set_actual_velocity(&mut self, velocity: i32) -> Result<(), Cia402PdoError> {
        self.write_actual_i32(Cia402PdoField::ActualVelocity, velocity)
    }

    /// Clear the simulated drive fault explicitly. This does not grant any
    /// lifecycle permit; the caller must still complete the recovery flow.
    pub fn clear_fault(&mut self) {
        self.statusword = 0x0027;
        self.error_code = 0;
    }

    pub fn step(
        &mut self,
        command: Cia402PdoCommand,
        gate: Cia402MotionGate,
    ) -> Result<Cia402PdoInputs, Cia402PdoError> {
        if DriveState::from_statusword(self.statusword).is_fault() {
            return Err(Cia402PdoError::MotionNotAllowed);
        }
        self.map.write_cyclic(&mut self.image, command, gate)?;
        self.publish_feedback(command.mode)?;
        match command.target {
            Cia402Target::Position(value) => {
                self.write_actual_i32(Cia402PdoField::ActualPosition, value)?
            }
            Cia402Target::Velocity(value) => {
                self.write_actual_i32(Cia402PdoField::ActualVelocity, value)?
            }
            Cia402Target::Torque(value) => self
                .map
                .entry(Cia402PdoField::ActualTorque)
                .ok_or(Cia402PdoError::MissingField(Cia402PdoField::ActualTorque))?
                .write_signed(&mut self.image, value as i64)
                .map_err(Cia402PdoError::Pdo)?,
        }
        self.map.read_inputs_for(&self.image, command.mode)
    }

    fn publish_feedback(&mut self, mode: OperatingMode) -> Result<(), Cia402PdoError> {
        self.map
            .entry(Cia402PdoField::Statusword)
            .ok_or(Cia402PdoError::MissingField(Cia402PdoField::Statusword))?
            .write_unsigned(&mut self.image, self.statusword as u64)
            .map_err(Cia402PdoError::Pdo)?;
        self.map
            .entry(Cia402PdoField::ModeDisplay)
            .ok_or(Cia402PdoError::MissingField(Cia402PdoField::ModeDisplay))?
            .write_signed(&mut self.image, mode.raw() as i64)
            .map_err(Cia402PdoError::Pdo)?;
        self.map
            .entry(Cia402PdoField::ErrorCode)
            .ok_or(Cia402PdoError::MissingField(Cia402PdoField::ErrorCode))?
            .write_unsigned(&mut self.image, self.error_code as u64)
            .map_err(Cia402PdoError::Pdo)?;
        Ok(())
    }

    /// Run the lifecycle decision and apply motion only when the guard grants
    /// it in this exact cycle. Any stop or hold action is fail-closed.
    pub fn step_with_lifecycle(
        &mut self,
        guard: &mut LifecycleGuard,
        cycle: u64,
        now_ns: u64,
        command: Cia402PdoCommand,
    ) -> Result<Cia402PdoInputs, Cia402PdoError> {
        let mut decision = guard.cycle_axes(cycle, now_ns);
        match decision.axis(0) {
            esop_lifecycle_guard::AxisDirective::EnableAllowed => self.step(
                command,
                Cia402MotionGate {
                    lifecycle_permit: true,
                    mode_confirmed: true,
                    operation_enabled: true,
                    setpoint_valid: true,
                },
            ),
            esop_lifecycle_guard::AxisDirective::Stop(
                esop_lifecycle_guard::StopAction::QuickStop,
            ) => {
                self.map
                    .write_control(&mut self.image, command.mode, CONTROLWORD_QUICK_STOP)?;
                self.publish_feedback(command.mode)?;
                let inputs = self.map.read_inputs_for(&self.image, command.mode)?;
                // The simulator commits its output image synchronously; a real
                // port must mark the decision only after successful TX submit.
                decision
                    .mark_stop_transmitted()
                    .map_err(|_| Cia402PdoError::MotionNotAllowed)?;
                Ok(inputs)
            }
            esop_lifecycle_guard::AxisDirective::Inhibit
            | esop_lifecycle_guard::AxisDirective::Stop(_) => {
                let stopping = matches!(
                    decision.axis(0),
                    esop_lifecycle_guard::AxisDirective::Stop(_)
                );
                self.map.write_control(
                    &mut self.image,
                    command.mode,
                    CONTROLWORD_DISABLE_VOLTAGE,
                )?;
                self.publish_feedback(command.mode)?;
                let inputs = self.map.read_inputs_for(&self.image, command.mode)?;
                if stopping {
                    decision
                        .mark_stop_transmitted()
                        .map_err(|_| Cia402PdoError::MotionNotAllowed)?;
                }
                Ok(inputs)
            }
        }
    }

    fn write_actual_i32(
        &mut self,
        field: Cia402PdoField,
        value: i32,
    ) -> Result<(), Cia402PdoError> {
        self.map
            .entry(field)
            .ok_or(Cia402PdoError::MissingField(field))?
            .write_signed(&mut self.image, value as i64)
            .map_err(Cia402PdoError::Pdo)
    }
}

#[derive(Debug)]
pub struct SimulatedPort {
    pending: [u8; MAX_ETHERNET_FRAME_LEN],
    pending_len: usize,
    pending_ready: bool,
    link_state: LinkState,
    now_ns: u64,
    response_wkc: u16,
    drop_next_response: bool,
    fail_next_tx: bool,
    tx_frames: usize,
    rx_frames: usize,
}

impl SimulatedPort {
    pub const fn new(response_wkc: u16) -> Self {
        Self {
            pending: [0; MAX_ETHERNET_FRAME_LEN],
            pending_len: 0,
            pending_ready: false,
            link_state: LinkState::Up,
            now_ns: 0,
            response_wkc,
            drop_next_response: false,
            fail_next_tx: false,
            tx_frames: 0,
            rx_frames: 0,
        }
    }

    pub const fn response_wkc(&self) -> u16 {
        self.response_wkc
    }

    pub fn set_response_wkc(&mut self, response_wkc: u16) {
        self.response_wkc = response_wkc;
    }

    pub const fn tx_frames(&self) -> usize {
        self.tx_frames
    }

    pub const fn rx_frames(&self) -> usize {
        self.rx_frames
    }

    pub const fn pending(&self) -> bool {
        self.pending_ready
    }

    pub const fn now_ns_value(&self) -> u64 {
        self.now_ns
    }

    pub fn set_now_ns(&mut self, now_ns: u64) {
        self.now_ns = now_ns;
    }

    pub fn advance_ns(&mut self, delta_ns: u64) {
        self.now_ns = self.now_ns.saturating_add(delta_ns);
    }

    pub fn set_link_state(&mut self, link_state: LinkState) {
        self.link_state = link_state;
    }

    /// The next valid TX is accepted but produces no RX response.
    pub fn drop_next_response(&mut self) {
        self.drop_next_response = true;
    }

    /// The next TX returns a deterministic hardware error.
    pub fn fail_next_tx(&mut self) {
        self.fail_next_tx = true;
    }

    /// Inject a raw frame as the next RX result without parsing or rewriting.
    pub fn inject_rx_frame(&mut self, frame: &[u8]) -> Result<(), PortError> {
        if frame.is_empty() || frame.len() > MAX_ETHERNET_FRAME_LEN {
            return Err(PortError::BufferTooSmall);
        }
        self.pending[..frame.len()].copy_from_slice(frame);
        self.pending_len = frame.len();
        self.pending_ready = true;
        Ok(())
    }

    fn build_response(&mut self, frame: &[u8]) -> Result<(), PortError> {
        if frame.is_empty() || frame.len() > MAX_ETHERNET_FRAME_LEN {
            return Err(PortError::BufferTooSmall);
        }
        self.pending[..frame.len()].copy_from_slice(frame);
        let datagram_count = FrameView::parse(&self.pending[..frame.len()])
            .map_err(|_| PortError::HardwareFault)?
            .datagram_count();

        let mut offset = ETHERNET_HEADER_LEN + ETHERCAT_FRAME_HEADER_LEN;
        for _ in 0..datagram_count {
            let header_end = offset
                .checked_add(esop_ethercat_core::wire::DATAGRAM_HEADER_LEN)
                .ok_or(PortError::HardwareFault)?;
            let header = DatagramHeader::decode(&self.pending[offset..header_end])
                .map_err(|_| PortError::HardwareFault)?;
            let payload_end = header_end
                .checked_add(header.length as usize)
                .ok_or(PortError::HardwareFault)?;
            let wkc_end = payload_end
                .checked_add(WORKING_COUNTER_LEN)
                .ok_or(PortError::HardwareFault)?;
            if wkc_end > frame.len() {
                return Err(PortError::HardwareFault);
            }
            self.pending[payload_end..wkc_end].copy_from_slice(&self.response_wkc.to_le_bytes());
            offset = wkc_end;
        }

        self.pending_len = frame.len();
        self.pending_ready = !self.drop_next_response;
        self.drop_next_response = false;
        Ok(())
    }
}

impl Default for SimulatedPort {
    fn default() -> Self {
        Self::new(1)
    }
}

impl EthercatPort for SimulatedPort {
    type Error = PortError;

    fn link_state(&self) -> LinkState {
        self.link_state
    }

    fn now_ns(&self) -> u64 {
        self.now_ns
    }

    fn tx_submit(&mut self, frame: &[u8]) -> Result<(), Self::Error> {
        if self.link_state == LinkState::Down {
            return Err(PortError::LinkDown);
        }
        if self.fail_next_tx {
            self.fail_next_tx = false;
            return Err(PortError::HardwareFault);
        }
        self.build_response(frame)?;
        self.tx_frames = self.tx_frames.saturating_add(1);
        Ok(())
    }

    fn rx_poll(
        &mut self,
        destination: &mut [u8; MAX_ETHERNET_FRAME_LEN],
    ) -> Result<RxPoll, Self::Error> {
        if self.link_state == LinkState::Down {
            return Ok(RxPoll::LinkDown);
        }
        if !self.pending_ready {
            return Ok(RxPoll::Empty);
        }
        destination[..self.pending_len].copy_from_slice(&self.pending[..self.pending_len]);
        self.pending_ready = false;
        self.rx_frames = self.rx_frames.saturating_add(1);
        Ok(RxPoll::Frame(self.pending_len))
    }
}

impl EthercatDmaTxPort for SimulatedPort {
    type Error = PortError;

    fn tx_submit(&mut self, _: DmaTxHandle, frame: &[u8]) -> Result<(), Self::Error> {
        EthercatPort::tx_submit(self, frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use esop_ethercat_core::wire::{Command, FrameBuilder};

    #[test]
    fn echoes_multiple_datagrams_and_rewrites_working_counters() {
        let mut tx = [0u8; MAX_ETHERNET_FRAME_LEN];
        let mut builder = FrameBuilder::new(&mut tx, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
        builder.push(Command::Lrw, 1, 0x1000, &[1, 2]).unwrap();
        builder.push(Command::Fprd, 2, 0x2000, &[3, 4, 5]).unwrap();
        let length = builder.finish().unwrap();

        let mut port = SimulatedPort::new(7);
        EthercatPort::tx_submit(&mut port, &tx[..length]).unwrap();
        let mut rx = [0u8; MAX_ETHERNET_FRAME_LEN];
        assert_eq!(port.rx_poll(&mut rx), Ok(RxPoll::Frame(length)));
        let view = FrameView::parse(&rx[..length]).unwrap();
        let datagrams: Vec<_> = view.datagrams().map(Result::unwrap).collect();
        assert_eq!(datagrams.len(), 2);
        assert_eq!(datagrams[0].payload, &[1, 2]);
        assert_eq!(datagrams[0].working_counter, 7);
        assert_eq!(datagrams[1].working_counter, 7);
        assert_eq!(port.tx_frames(), 1);
        assert_eq!(port.rx_frames(), 1);
    }

    #[test]
    fn drop_and_link_controls_are_deterministic() {
        let mut tx = [0u8; MAX_ETHERNET_FRAME_LEN];
        let mut builder = FrameBuilder::new(&mut tx, [0xFF; 6], [1, 2, 3, 4, 5, 6]).unwrap();
        builder.push(Command::Lrd, 1, 0, &[]).unwrap();
        let length = builder.finish().unwrap();

        let mut port = SimulatedPort::default();
        port.drop_next_response();
        EthercatPort::tx_submit(&mut port, &tx[..length]).unwrap();
        let mut rx = [0u8; MAX_ETHERNET_FRAME_LEN];
        assert_eq!(port.rx_poll(&mut rx), Ok(RxPoll::Empty));

        port.set_link_state(LinkState::Down);
        assert_eq!(
            EthercatPort::tx_submit(&mut port, &tx[..length]),
            Err(PortError::LinkDown)
        );
        assert_eq!(port.rx_poll(&mut rx), Ok(RxPoll::LinkDown));
        port.set_now_ns(10);
        port.advance_ns(5);
        assert_eq!(port.now_ns_value(), 15);
    }
}
