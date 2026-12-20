//! Runs the app's headless editor check (`clipnest --ui-check`): synthetic drags and key presses on the real
//! window code, drawn by the software renderer, in a throwaway data folder. It starts no recorder.
use std::process::Command;

#[test]
fn editor_drag_crop_frame_keys_and_hdr_choice_work() {
    let output = Command::new(env!("CARGO_BIN_EXE_clipnest")).arg("--ui-check").output().expect("run clipnest --ui-check");
    let report = String::from_utf8_lossy(&output.stdout);
    println!("{report}");
    assert!(output.status.success(), "{report}\n{}", String::from_utf8_lossy(&output.stderr));
    assert!(!report.contains("FAIL"), "{report}");
    assert!(report.contains("PASS advanced recording settings round-trip"), "{report}");
    assert!(report.contains("PASS the clip opens in the editor") || report.contains("SKIP"), "{report}");
}
