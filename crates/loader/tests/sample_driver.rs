// SPDX-License-Identifier: GPL-3.0-or-later
//! The documented sample driver (packaging/loader/sample-driver.py) against
//! the program loader: the contract in docs/LOADER.md works end to end.

use std::path::PathBuf;

use drivesalvage_loader::{open, run, Disposition, Error, State};

#[test]
fn sample_driver_end_to_end() {
    if std::process::Command::new("python3")
        .arg("--version")
        .output()
        .is_err()
    {
        eprintln!("python3 not available: sample driver test skipped");
        return;
    }
    let script =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../packaging/loader/sample-driver.py");
    let state = std::env::temp_dir().join(format!("ds-sample-loader-{}.json", std::process::id()));
    let _ = std::fs::remove_file(&state);
    std::env::set_var("DS_SAMPLE_LOADER_STATE", &state);
    let mut l = open(&format!("program:{}", script.display())).unwrap();
    let i = l.info().unwrap();
    assert_eq!((i.name.as_str(), i.drives.len()), ("Sample robot", 1));
    l.home().unwrap();
    let mut n = 0;
    let s = run(l.as_mut(), 0, None, &|| false, &mut || {
        n += 1;
        if n == 3 {
            Disposition::Reject
        } else {
            Disposition::Accept
        }
    });
    assert_eq!(
        (s.accepted, s.rejected, s.ended.as_str()),
        (4, 1, "input-empty")
    );
    let st = l.status().unwrap();
    assert_eq!(st.state, State::Ready);
    assert_eq!(
        (st.input, st.output, st.reject),
        (Some(0), Some(4), Some(1))
    );
    assert_eq!(l.load(0), Err(Error::InputEmpty));
    assert!(matches!(l.load(3), Err(Error::NotFound(_))));
    assert!(matches!(l.unload(0), Err(Error::NoDisc(_))));
    l.pause().unwrap();
    assert_eq!(l.status().unwrap().state, State::Paused);
    let _ = std::fs::remove_file(&state);
}
