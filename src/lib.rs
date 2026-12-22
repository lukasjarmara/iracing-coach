//! iRacing Career Pace Coach: braking countdown beeps, a live dual-trace overlay and an
//! optional NVIDIA NIM race engineer, driven by iRacing's 60 Hz shared memory.

pub mod app;
pub mod beeps;
pub mod config;
pub mod debrief;
pub mod engine;
pub mod garage61;
pub mod irsdk;
pub mod live_bar;
pub mod nim;
pub mod overlay;
pub mod setups;
pub mod storage;
pub mod supervisor;
pub mod telemetry;
pub mod theme;
pub mod update;
