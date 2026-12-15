use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tempfile::TempDir;
use termledge::app::{AppController, PaneConnState};
use termledge_core::store::Store;
use termledge_core::terminal::{SmartCdTarget, parse_smart_cd_command};
use termledge_core::transport::{SessionTransport, TransportError};
use termledge_core::workspace::PaneId;
use termledge_sftp::clean_local_path;

#[cfg(windows)]
const TEST_SHELL: &str = "cmd.exe";
#[cfg(not(windows))]
const TEST_SHELL: &str = "/bin/sh";

struct RecordingTransport {
    written: Arc<Mutex<Vec<u8>>>,
}

impl SessionTransport for RecordingTransport {
    fn write(&self, data: &[u8]) -> Result<(), TransportError> {
        self.written.lock().unwrap().extend_from_slice(data);
        Ok(())
    }

    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) {}
}

struct FailingTransport {
    attempts: Arc<AtomicUsize>,
}

impl SessionTransport for FailingTransport {
    fn write(&self, _data: &[u8]) -> Result<(), TransportError> {
        self.attempts.fetch_add(1, Ordering::SeqCst);
        Err(TransportError::Closed)
    }

    fn resize(&self, _cols: u16, _rows: u16) -> Result<(), TransportError> {
        Ok(())
    }

    fn close(&self) {}
}

fn new_controller() -> AppController {
    let store = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    AppController::new(store, rt)
}

fn open_recorded_local_pane(
    ctrl: &mut AppController,
    split_vertical: Option<bool>,
) -> (PaneId, Arc<Mutex<Vec<u8>>>) {
    let pid = ctrl.open_local_tab(Some(TEST_SHELL), split_vertical);
    let written = Arc::new(Mutex::new(Vec::new()));
    {
        let pane = ctrl.panes.get_mut(&pid).expect("local pane exists");
        if let Some(old) = pane.transport.take() {
            old.close();
        }
        pane.transport = Some(Arc::new(RecordingTransport {
            written: written.clone(),
        }));
        pane.conn_state = PaneConnState::Connected;
    }
    (pid, written)
}

fn take_written(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let mut guard = buf.lock().unwrap();
    let out = String::from_utf8(guard.clone()).expect("valid utf-8 cd command");
    guard.clear();
    out
}

fn canon_dir(path: &Path) -> PathBuf {
    clean_local_path(std::fs::canonicalize(path).expect("canonicalize existing dir"))
}

fn entry_names(ctrl: &AppController, pid: PaneId) -> Vec<String> {
    ctrl.explorer_local_entries
        .get(&pid)
        .map(|list| list.iter().map(|e| e.name.clone()).collect())
        .unwrap_or_default()
}

fn run_smart_cd(ctrl: &mut AppController, pid: PaneId, command: &str) {
    let target = parse_smart_cd_command(command).expect("standalone cd command must parse");
    ctrl.apply_smart_cd_target(pid, &target);
}

#[test]
fn go_to_dir_on_directory_syncs_sidebar_before_cd_parent_and_cd_previous() {
    let tmp = TempDir::new().unwrap();
    let alpha = tmp.path().join("alpha");
    let nested = alpha.join("nested");
    let deep = nested.join("deep");
    let beta = tmp.path().join("beta");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::create_dir_all(&beta).unwrap();
    std::fs::write(alpha.join("alpha.txt"), b"a").unwrap();
    std::fs::write(nested.join("nested.txt"), b"n").unwrap();
    std::fs::write(deep.join("deep.txt"), b"d").unwrap();
    std::fs::write(beta.join("beta.txt"), b"b").unwrap();

    let canon_alpha = canon_dir(&alpha);
    let canon_nested = canon_dir(&nested);
    let canon_beta = canon_dir(&beta);

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    ctrl.explorer_navigate(&canon_alpha.to_string_lossy());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    ctrl.ui_dirty = false;

    // File Explorer "Go to this directory" on a subdirectory must both send `cd`
    // and update the sidebar state so subsequent relative `cd` commands stay aligned.
    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);

    let sent = take_written(&buf);
    #[cfg(not(windows))]
    assert_eq!(sent, format!("cd '{}'\r", canon_nested.to_string_lossy()));
    #[cfg(windows)]
    assert!(sent.contains(&*canon_nested.to_string_lossy()) && sent.ends_with('\r'));

    assert!(
        ctrl.ui_dirty,
        "explorer_go_to_dir must mark ui_dirty when the sidebar directory changes"
    );
    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_nested),
        "sidebar directory must update to the Go-to-directory target instead of staying stale"
    );
    assert!(
        entry_names(&ctrl, pid).contains(&"nested.txt".to_string()),
        "sidebar entries must refresh to the new directory contents"
    );
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pid).map(String::as_str),
        Some(canon_alpha.to_string_lossy().as_ref()),
        "previous directory must record the pre-jump directory for `cd -`"
    );

    // Typing `cd ..` in the terminal moves from `alpha/nested` back to `alpha`
    // (NOT to `tmp`, which happens if the sidebar stayed stale at `alpha`).
    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_alpha),
        "`cd ..` after Go to directory must land in the parent of the jumped-to directory"
    );
    assert!(entry_names(&ctrl, pid).contains(&"alpha.txt".to_string()));

    // Typing `cd -` toggles back to `alpha/nested`.
    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_nested));

    // Jumping to a sibling via Go to directory then immediately typing `cd -`
    // must return to `alpha/nested`.
    ctrl.explorer_go_to_dir(&canon_beta.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_beta));
    assert!(entry_names(&ctrl, pid).contains(&"beta.txt".to_string()));
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pid).map(String::as_str),
        Some(canon_nested.to_string_lossy().as_ref())
    );

    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_nested),
        "`cd -` immediately after Go to directory must return to the prior directory"
    );

    ctrl.close_pane(pid);
}

#[test]
fn go_to_dir_on_file_with_spaces_and_apostrophe_syncs_parent_then_cd_parent_and_cd_previous() {
    let tmp = TempDir::new().unwrap();
    let start = tmp.path().join("start");
    let project = tmp.path().join("team's workspace");
    let sub = project.join("sub dir");
    std::fs::create_dir_all(&start).unwrap();
    std::fs::create_dir_all(&sub).unwrap();
    let file = sub.join("notes.txt");
    std::fs::write(&file, b"hello").unwrap();

    let canon_start = canon_dir(&start);
    let canon_project = canon_dir(&project);
    let canon_sub = canon_dir(&sub);
    let canon_file = canon_sub.join("notes.txt");

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    ctrl.explorer_navigate(&canon_start.to_string_lossy());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_start));

    ctrl.explorer_go_to_dir(&canon_file.to_string_lossy(), false);

    let sent = take_written(&buf);
    #[cfg(not(windows))]
    {
        let escaped = canon_sub.to_string_lossy().replace('\'', "'\\''");
        assert_eq!(sent, format!("cd '{escaped}'\r"));
    }
    #[cfg(windows)]
    assert!(sent.ends_with('\r'));

    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_sub),
        "Go to directory on a file must sync the sidebar to the file's parent directory"
    );
    assert!(entry_names(&ctrl, pid).contains(&"notes.txt".to_string()));
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pid).map(String::as_str),
        Some(canon_start.to_string_lossy().as_ref())
    );

    // Immediate `cd -` after Go to directory on a file returns to `start`.
    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_start));

    // Jump to the file's directory again, then `cd ..` -> `team's workspace`, then `cd -` -> `sub dir`.
    ctrl.explorer_go_to_dir(&canon_file.to_string_lossy(), false);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_sub));

    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_project));

    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_sub));

    ctrl.close_pane(pid);
}

#[test]
fn go_to_dir_respects_disabled_explorer_follow_cwd_setting() {
    let tmp = TempDir::new().unwrap();
    let alpha = tmp.path().join("alpha");
    let nested = alpha.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(alpha.join("alpha.txt"), b"a").unwrap();
    let nested_file = nested.join("nested.txt");
    std::fs::write(&nested_file, b"n").unwrap();

    let canon_alpha = canon_dir(&alpha);
    let canon_nested = canon_dir(&nested);
    let canon_nested_file = canon_nested.join("nested.txt");

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    ctrl.explorer_navigate(&canon_alpha.to_string_lossy());
    ctrl.explorer_prev_dirs.remove(&pid);
    ctrl.settings.explorer_follow_cwd = false;

    // Directory target still sends `cd` to the terminal, but leaves the sidebar alone.
    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    let sent = take_written(&buf);
    #[cfg(not(windows))]
    assert_eq!(sent, format!("cd '{}'\r", canon_nested.to_string_lossy()));
    #[cfg(windows)]
    assert!(sent.ends_with('\r'));

    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_alpha),
        "sidebar must not follow Go to directory when explorer_follow_cwd is disabled"
    );
    assert!(entry_names(&ctrl, pid).contains(&"alpha.txt".to_string()));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);

    // File target behaves the same while follow is disabled.
    ctrl.explorer_go_to_dir(&canon_nested_file.to_string_lossy(), false);
    assert!(!take_written(&buf).is_empty());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));

    // Subsequent `cd ..` and `cd -` must also remain suppressed.
    run_smart_cd(&mut ctrl, pid, "cd ..");
    ctrl.apply_smart_cd_target(pid, &SmartCdTarget::Previous);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));

    ctrl.close_pane(pid);
}

#[test]
fn go_to_dir_leaves_sidebar_unchanged_on_failed_write_disconnected_or_invalid_paths() {
    let tmp = TempDir::new().unwrap();
    let alpha = tmp.path().join("alpha");
    let nested = alpha.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(alpha.join("alpha.txt"), b"a").unwrap();
    let nested_file = nested.join("nested.txt");
    std::fs::write(&nested_file, b"n").unwrap();

    let canon_alpha = canon_dir(&alpha);
    let canon_nested = canon_dir(&nested);
    let canon_nested_file = canon_nested.join("nested.txt");
    let missing = canon_dir(tmp.path()).join("does-not-exist");

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    ctrl.explorer_navigate(&canon_alpha.to_string_lossy());
    ctrl.explorer_prev_dirs.remove(&pid);

    // 1. Failing transport write must not mutate sidebar directory or history.
    let attempts = Arc::new(AtomicUsize::new(0));
    {
        let pane = ctrl.panes.get_mut(&pid).unwrap();
        pane.transport = Some(Arc::new(FailingTransport {
            attempts: attempts.clone(),
        }));
    }
    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    assert_eq!(attempts.load(Ordering::SeqCst), 1);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    assert!(entry_names(&ctrl, pid).contains(&"alpha.txt".to_string()));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);

    // 2. Disconnected pane must neither write nor mutate sidebar state.
    {
        let pane = ctrl.panes.get_mut(&pid).unwrap();
        pane.transport = Some(Arc::new(RecordingTransport {
            written: buf.clone(),
        }));
        pane.conn_state = PaneConnState::Disconnected;
    }
    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    assert!(take_written(&buf).is_empty());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);

    // 3. Reconnected pane rejects empty and control-character paths without writing or moving sidebar.
    ctrl.panes.get_mut(&pid).unwrap().conn_state = PaneConnState::Connected;
    for bad in [
        "",
        "/tmp/bad\nid",
        "/tmp/bad\rid",
        "/tmp/bad\0id",
        "/tmp/bad\x1b]7;file:///etc\x07",
    ] {
        ctrl.explorer_go_to_dir(bad, true);
    }
    assert!(take_written(&buf).is_empty());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);

    // 4. Nonexistent directory or regular file mistakenly flagged `is_dir = true`
    // must not corrupt sidebar state or flash an explorer error banner.
    ctrl.explorer_go_to_dir(&missing.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);
    assert!(!ctrl.explorer_error.contains_key(&pid));

    ctrl.explorer_go_to_dir(&canon_nested_file.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pid), None);
    assert!(!ctrl.explorer_error.contains_key(&pid));

    ctrl.close_pane(pid);
}

#[test]
fn go_to_dir_and_follow_up_cd_stay_isolated_across_split_panes() {
    let tmp = TempDir::new().unwrap();
    let pane_a_root = tmp.path().join("pane-a");
    let pane_a_child = pane_a_root.join("child-a");
    let pane_b_root = tmp.path().join("pane-b");
    let pane_b_child = pane_b_root.join("child-b");
    std::fs::create_dir_all(&pane_a_child).unwrap();
    std::fs::create_dir_all(&pane_b_child).unwrap();
    std::fs::write(pane_a_root.join("a-root.txt"), b"ar").unwrap();
    std::fs::write(pane_a_child.join("a-child.txt"), b"ac").unwrap();
    std::fs::write(pane_b_root.join("b-root.txt"), b"br").unwrap();
    std::fs::write(pane_b_child.join("b-child.txt"), b"bc").unwrap();

    let canon_a_root = canon_dir(&pane_a_root);
    let canon_a_child = canon_dir(&pane_a_child);
    let canon_b_root = canon_dir(&pane_b_root);
    let canon_b_child = canon_dir(&pane_b_child);

    let mut ctrl = new_controller();
    let (pane_a, buf_a) = open_recorded_local_pane(&mut ctrl, None);
    ctrl.explorer_navigate(&canon_a_root.to_string_lossy());
    ctrl.explorer_prev_dirs.remove(&pane_a);

    let (pane_b, buf_b) = open_recorded_local_pane(&mut ctrl, Some(true));
    assert_eq!(ctrl.active_focused_pane_id(), Some(pane_b));
    ctrl.explorer_navigate(&canon_b_root.to_string_lossy());
    ctrl.explorer_prev_dirs.remove(&pane_b);

    // Go to directory while pane_b is focused must affect ONLY pane_b.
    ctrl.explorer_go_to_dir(&canon_b_child.to_string_lossy(), true);
    assert!(take_written(&buf_a).is_empty());
    assert!(!take_written(&buf_b).is_empty());
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_b), Some(&canon_b_child));
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pane_b).map(String::as_str),
        Some(canon_b_root.to_string_lossy().as_ref())
    );
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_a), Some(&canon_a_root));
    assert_eq!(ctrl.explorer_prev_dirs.get(&pane_a), None);
    assert!(entry_names(&ctrl, pane_a).contains(&"a-root.txt".to_string()));

    // `cd ..` in pane_b returns pane_b to b_root without touching pane_a.
    run_smart_cd(&mut ctrl, pane_b, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_b), Some(&canon_b_root));
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_a), Some(&canon_a_root));

    // Switch focus to pane_a and verify Go to directory isolates in the opposite direction.
    let active_tab_id = ctrl.active_tab_id().expect("active tab");
    ctrl.tabs
        .iter_mut()
        .find(|t| t.id == active_tab_id)
        .expect("tab exists")
        .focused_pane = pane_a;

    ctrl.explorer_go_to_dir(&canon_a_child.to_string_lossy(), true);
    assert!(!take_written(&buf_a).is_empty());
    assert!(take_written(&buf_b).is_empty());
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_a), Some(&canon_a_child));
    assert!(entry_names(&ctrl, pane_a).contains(&"a-child.txt".to_string()));
    assert_eq!(ctrl.explorer_local_dirs.get(&pane_b), Some(&canon_b_root));
    assert!(entry_names(&ctrl, pane_b).contains(&"b-root.txt".to_string()));

    ctrl.close_pane(pane_b);
    ctrl.close_pane(pane_a);
}

#[test]
fn go_to_dir_initializes_fresh_sidebar_clears_error_and_preserves_prev_on_redundant_sync() {
    let tmp = TempDir::new().unwrap();
    let alpha = tmp.path().join("alpha");
    let nested = alpha.join("nested");
    let deep = nested.join("deep");
    std::fs::create_dir_all(&deep).unwrap();
    std::fs::write(nested.join("nested.txt"), b"n").unwrap();

    let canon_alpha = canon_dir(&alpha);
    let canon_nested = canon_dir(&nested);

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    // 1. Fresh pane with no prior sidebar state and a stale error message.
    assert!(!ctrl.explorer_local_dirs.contains_key(&pid));
    ctrl.explorer_error
        .insert(pid, "Previous error".to_string());

    // Pass an unnormalized path containing `.` and `..` segments.
    let unnormalized = canon_alpha.join(".").join("nested").join("deep").join("..");
    ctrl.explorer_go_to_dir(&unnormalized.to_string_lossy(), true);
    assert!(!take_written(&buf).is_empty());

    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_nested),
        "Go to directory on a fresh pane must canonicalize and initialize explorer_local_dirs"
    );
    assert!(entry_names(&ctrl, pid).contains(&"nested.txt".to_string()));
    assert!(
        !ctrl.explorer_error.contains_key(&pid),
        "successful sidebar sync after Go to directory must clear stale explorer_error"
    );

    // `cd ..` resolves against `canon_nested` -> `canon_alpha`.
    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));

    // 2. Jump to `nested` (setting prev = `alpha`), then receive a redundant OSC 7
    // sync for `nested` (as shells emit after running the `cd` command).
    // `explorer_prev_dirs` must stay `alpha`, not get overwritten with `nested`.
    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_nested));
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pid).map(String::as_str),
        Some(canon_alpha.to_string_lossy().as_ref())
    );

    ctrl.apply_terminal_cwd_sync(pid, &canon_nested.to_string_lossy());
    assert_eq!(
        ctrl.explorer_prev_dirs.get(&pid).map(String::as_str),
        Some(canon_alpha.to_string_lossy().as_ref()),
        "redundant OSC 7 confirmation for the same directory must not clobber explorer_prev_dirs"
    );

    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));

    ctrl.close_pane(pid);
}

#[test]
fn go_to_dir_clears_pending_cd_sync_and_skips_sidebar_update_in_alt_screen() {
    let tmp = TempDir::new().unwrap();
    let alpha = tmp.path().join("alpha");
    let nested = alpha.join("nested");
    std::fs::create_dir_all(&nested).unwrap();
    std::fs::write(alpha.join("alpha.txt"), b"a").unwrap();
    std::fs::write(nested.join("nested.txt"), b"n").unwrap();

    let canon_alpha = canon_dir(&alpha);
    let canon_nested = canon_dir(&nested);

    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);

    ctrl.explorer_navigate(&canon_alpha.to_string_lossy());
    ctrl.explorer_prev_dirs.remove(&pid);

    // A fullscreen TUI in alt-screen will not execute a shell `cd`, so the sidebar must not drift.
    ctrl.panes.get(&pid).unwrap().engine.advance(b"\x1b[?1049h");
    ctrl.panes.get_mut(&pid).unwrap().pending_cd_sync = Some((
        SmartCdTarget::Path("..".to_string()),
        std::time::Instant::now(),
    ));

    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    assert!(
        take_written(&buf).is_empty(),
        "the editor must receive no input"
    );
    assert!(
        ctrl.panes.get(&pid).unwrap().pending_cd_sync.is_none(),
        "Go to directory must discard any queued heuristic cd sync"
    );
    assert_eq!(
        ctrl.explorer_local_dirs.get(&pid),
        Some(&canon_alpha),
        "sidebar must not update while the terminal is in alt-screen"
    );

    // Exiting alt-screen restores normal Go-to-directory sync and clears pending_cd_sync.
    ctrl.panes.get(&pid).unwrap().engine.advance(b"\x1b[?1049l");
    ctrl.panes.get_mut(&pid).unwrap().pending_cd_sync = Some((
        SmartCdTarget::Path("..".to_string()),
        std::time::Instant::now(),
    ));

    ctrl.explorer_go_to_dir(&canon_nested.to_string_lossy(), true);
    assert!(!take_written(&buf).is_empty());
    assert!(ctrl.panes.get(&pid).unwrap().pending_cd_sync.is_none());
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_nested));

    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs.get(&pid), Some(&canon_alpha));

    ctrl.close_pane(pid);
}

#[test]
fn browsing_then_jumping_to_the_visible_directory_uses_the_shell_previous_dir() {
    let tmp = TempDir::new().unwrap();
    let base = canon_dir(tmp.path());
    let alpha = base.join("alpha");
    let beta = base.join("beta");
    let gamma = base.join("gamma");
    for path in [&alpha, &beta, &gamma] {
        std::fs::create_dir(path).unwrap();
    }
    let mut ctrl = new_controller();
    let (pid, _) = open_recorded_local_pane(&mut ctrl, None);
    ctrl.apply_terminal_cwd_sync(pid, &alpha.to_string_lossy());
    ctrl.explorer_navigate(&beta.to_string_lossy());
    ctrl.explorer_navigate(&gamma.to_string_lossy());
    ctrl.explorer_go_to_dir(&gamma.join("file.txt").to_string_lossy(), false);
    assert_eq!(ctrl.explorer_prev_dirs[&pid], alpha.to_string_lossy());
    ctrl.explorer_navigate(&beta.to_string_lossy());
    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs[&pid], alpha);
    ctrl.explorer_navigate(&gamma.to_string_lossy());
    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs[&pid], base);
}

#[test]
fn reenable_follow_after_go_to_dir_uses_the_new_shell_location() {
    let tmp = TempDir::new().unwrap();
    let base = canon_dir(tmp.path());
    let nested = base.join("one/two");
    std::fs::create_dir_all(&nested).unwrap();
    let mut ctrl = new_controller();
    let (pid, _) = open_recorded_local_pane(&mut ctrl, None);
    ctrl.apply_terminal_cwd_sync(pid, &base.to_string_lossy());
    ctrl.settings.explorer_follow_cwd = false;
    ctrl.explorer_go_to_dir(&nested.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs[&pid], base);
    ctrl.settings.explorer_follow_cwd = true;
    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs[&pid], base.join("one"));
    run_smart_cd(&mut ctrl, pid, "cd -");
    assert_eq!(ctrl.explorer_local_dirs[&pid], nested);
}

#[cfg(unix)]
#[test]
fn local_link_keeps_logical_parent_after_sidebar_browsing() {
    let tmp = TempDir::new().unwrap();
    let base = canon_dir(tmp.path());
    let real = base.join("real");
    let links = base.join("links");
    let link = links.join("workspace");
    std::fs::create_dir(&links).unwrap();
    std::fs::create_dir(&real).unwrap();
    std::os::unix::fs::symlink(&real, &link).unwrap();
    let mut ctrl = new_controller();
    let (pid, _) = open_recorded_local_pane(&mut ctrl, None);
    ctrl.explorer_go_to_dir(&link.to_string_lossy(), true);
    assert_eq!(ctrl.explorer_local_dirs[&pid], real);
    ctrl.explorer_navigate(&base.to_string_lossy());
    run_smart_cd(&mut ctrl, pid, "cd ..");
    assert_eq!(ctrl.explorer_local_dirs[&pid], links);
}

#[test]
fn foreground_command_does_not_optimistically_move_sidebar() {
    let tmp = TempDir::new().unwrap();
    let base = canon_dir(tmp.path());
    let nested = base.join("nested");
    std::fs::create_dir(&nested).unwrap();
    let mut ctrl = new_controller();
    let (pid, buf) = open_recorded_local_pane(&mut ctrl, None);
    ctrl.apply_terminal_cwd_sync(pid, &base.to_string_lossy());
    ctrl.panes[&pid].engine.advance(b"\x1b]133;C\x07");
    assert!(!ctrl.panes[&pid].can_change_directory());
    ctrl.explorer_go_to_dir(&nested.to_string_lossy(), true);
    assert!(take_written(&buf).is_empty());
    assert_eq!(ctrl.explorer_local_dirs[&pid], base);
    ctrl.panes[&pid].engine.advance(b"\x1b]133;A\x07");
    assert!(ctrl.panes[&pid].can_change_directory());
    ctrl.explorer_go_to_dir(&nested.to_string_lossy(), true);
    assert!(!take_written(&buf).is_empty());
    assert_eq!(ctrl.explorer_local_dirs[&pid], nested);
}
