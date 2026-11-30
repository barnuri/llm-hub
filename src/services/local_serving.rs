//! Native local serving: the hub starts one inference process per registry model on demand.

pub mod command;
pub mod gate_file;
pub mod memory;
pub mod mistralrs_flags;
pub mod pool;
pub mod registry_rows;
pub mod watchdog;
pub mod worker;
