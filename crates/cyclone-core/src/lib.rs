//! Cyclone IV Studio core: profile-driven board data, QSF handling, VHDL
//! elaboration and deadlock-free subprocess execution.

pub mod board;
pub mod board_map;
pub mod decoders;
pub mod elaboration;
pub mod live_session;
pub mod live_wrapper;
pub mod lint;
pub mod pin_assigner;
pub mod process;
pub mod qsf;
pub mod sim_batch;
pub mod vcd;
