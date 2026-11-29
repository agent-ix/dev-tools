// SPDX-License-Identifier: MIT
//! Native read-only kache fixture with explicit down and slow markers.
/// Trace: FR-015-AC-5. Provenance: SWM-535.
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let binary = std::env::current_exe()?;
    if binary.with_extension("slow").exists() {
        std::thread::sleep(std::time::Duration::from_secs(30));
    }
    let text = match std::env::args().nth(1).as_deref() {
        Some("config") => include_str!("../../src/sample/fixtures/host_b-config.json"),
        Some("stats") => include_str!("../../src/sample/fixtures/host_b-stats.json"),
        Some("explain") => include_str!("../../src/sample/fixtures/host_b-explain.json"),
        _ => return Err("unexpected observation command".into()),
    };
    if binary.with_extension("down").exists() {
        print!("{}", text.replace("\"daemon_connected\": true", "\"daemon_connected\": false"));
    } else {
        print!("{text}");
    }
    Ok(())
}
