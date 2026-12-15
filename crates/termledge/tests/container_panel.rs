#![cfg(unix)]

use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::platform::{Platform, WindowAdapter};
use slint::{ComponentHandle, Model};
use std::os::unix::fs::PermissionsExt;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termledge::app::AppController;
use termledge_core::store::Store;
use termledge_ui::{AppWindow, HostTools};

struct Headless;
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, slint::PlatformError> {
        Ok(MinimalSoftwareWindow::new(RepaintBufferType::ReusedBuffer))
    }
}

#[test]
fn local_container_listing() {
    // Scope PATH to a separate test process so parallel tests keep their normal CLI lookup.
    if std::env::var_os("TERMLEDGE_CONTAINER_FIXTURE").is_none() {
        let dir = tempfile::tempdir().unwrap();
        for program in ["docker", "podman", "incus"] {
            let exe = dir.path().join(program);
            std::fs::write(
                &exe,
                r#"#!/bin/sh
set -eu
name=${0##*/}
[ "$#" -eq 4 ]
case "$name" in
    docker|podman)
        [ "$1 $2 $3" = "ps -a --format" ]
        [ "$4" = '{{.Names}}|{{.Status}}|{{.Image}}' ]
        echo "$name|Up 3 hours|repo/service:v1" ;;
    incus)
        [ "$*" = "list --format=csv -c nst" ]
        echo 'incus,STOPPED,VIRTUAL-MACHINE' ;;
esac
"#,
            )
            .unwrap();
            std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "local_container_listing"])
            .env("TERMLEDGE_CONTAINER_FIXTURE", "1")
            .env("PATH", dir.path())
            .output()
            .unwrap();
        assert!(
            child.status.success(),
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        return;
    }

    slint::platform::set_platform(Box::new(Headless)).unwrap();
    let app = AppWindow::new().unwrap();
    let mut ctrl = AppController::new(
        Arc::new(Mutex::new(Store::open_in_memory().unwrap())),
        tokio::runtime::Runtime::new().unwrap(),
    );
    let ui = app.global::<HostTools>();
    ctrl.open_tool_panel(&app, 4);
    assert_eq!(ui.get_host_id(), "local");
    for (engine, expected) in [(0, "docker"), (1, "podman"), (2, "incus")] {
        if engine != 0 {
            ui.set_engine(engine);
            ctrl.refresh_host_panel(&app);
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while ui.get_loading() {
            assert!(Instant::now() < deadline);
            std::thread::sleep(Duration::from_millis(5));
            ctrl.tick(&app);
        }
        assert!(ui.get_error().is_empty(), "{}", ui.get_error());
        let row = ui.get_rows().row_data(0).unwrap();
        assert_eq!(row.name, expected);
        assert_eq!(row.running, engine != 2);
        assert_eq!(
            row.detail,
            if engine == 2 {
                "VIRTUAL-MACHINE"
            } else {
                "repo/service:v1"
            }
        );
    }
}
