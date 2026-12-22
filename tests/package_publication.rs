mod common;

use common::Fixture;
use std::fs::{self, File};
use std::os::unix::fs::symlink;

#[test]
fn failed_same_version_download_preserves_live_artifact() {
    let f = Fixture::new();
    let old = f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, asset: new, bin: {demo: new} }\n");
    f.executable("commands/curl", "#!/bin/sh\ncase \"$*\" in\n  *--url*) exit 22;;\nesac\nprintf '%s\\n' '{\"tag_name\":\"1\",\"assets\":[{\"name\":\"new\",\"browser_download_url\":\"https://example.invalid/new\"}]}'\n");
    let out = f.run(&["sync"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("exit status: 22"));
    f.assert_installed(&old);

    f.executable("commands/curl", r#"#!/bin/sh
while [ "$#" -gt 0 ]; do
    if [ "$1" = -o ]; then
        printf '%s\n' '#!/bin/sh' 'echo new' > "$2"
        exit
    fi
    shift
done
printf '%s\n' '{"tag_name":"1","assets":[{"name":"new","browser_download_url":"https://example.invalid/new"}]}'
"#);
    let out = f.run(&["sync"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let command = f.0.join("data/grabbit/bin/demo");
    let target = fs::read_link(&command).unwrap();
    assert_ne!(target, old);
    assert_eq!(fs::read_to_string(target).unwrap(), "#!/bin/sh\necho new\n");

    f.executable("commands/curl", "#!/bin/sh\nexit 99\n");
    let out = f.run(&["sync"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
}

#[test]
fn failed_dest_update_preserves_live_command() {
    let f = Fixture::new();
    let old = f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, asset: demo, dest: '~/occupied', bin: [demo] }\n");
    f.write("occupied", "keep");
    fs::create_dir_all(f.0.join("data/grabbit/demo/2")).unwrap();
    f.executable("data/grabbit/demo/2/demo", "#!/bin/sh\necho new\n");
    f.write("data/grabbit/demo/2/.grabbit-ok", "");
    f.executable("commands/curl", "#!/bin/sh\nprintf '%s\\n' '{\"tag_name\":\"2\",\"assets\":[{\"name\":\"demo\",\"browser_download_url\":\"https://example.invalid/demo\"}]}'\n");
    let out = f.run(&["update", "demo"]);
    assert!(!out.status.success());
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(errors.contains("exists and is not grabbit's link"), "{errors}");
    f.assert_installed(&old);
    assert_eq!(fs::read_to_string(f.0.join("occupied")).unwrap(), "keep");
}

#[test]
fn a_failed_flatpak_repin_keeps_the_launcher() {
    let f = Fixture::new();
    let store = f.0.join("data/grabbit");
    let dir = store.join("demo/1");
    fs::create_dir_all(&dir).unwrap();
    let launcher = dir.join("flatpak-run");
    f.executable("data/grabbit/demo/1/flatpak-run", "#!/bin/sh\nexit 0\n");
    f.write("data/grabbit/demo/1/.grabbit-ok", "");
    f.write("data/grabbit/demo/1/flatpak-id", "org.example.Demo");
    symlink(&launcher, store.join("bin/demo")).unwrap();
    f.manifest("flathub:\n  demo: org.example.Demo\n");
    f.write("config/grabbit/grabbit.lock", "[demo]\nversion = '1'\nurl = 'org.example.Demo'\nhash = 'old'\n");
    f.executable("commands/flatpak", "#!/bin/sh\ncase \"$1\" in\n  remote-add) exit 0;;\n  info) echo drift;;\n  update) exit 22;;\n  *) exit 99;;\nesac\n");
    let out = f.run(&["sync"]);
    assert!(!out.status.success());
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(errors.contains("exit status: 22"), "{errors}");
    assert_eq!(fs::read_link(store.join("bin/demo")).unwrap(), launcher);
    assert!(launcher.is_file());
}

#[test]
fn rejects_a_destination_used_by_two_packages() {
    let f = Fixture::new();
    f.manifest("github:\n  one: { src: owner/one, dest: '~/shared' }\n  two: { src: owner/two, dest: '$HOME/shared' }\n");
    let out = f.run(&["sync"]);
    let errors = String::from_utf8_lossy(&out.stderr);
    assert!(!out.status.success());
    assert!(errors.contains("is also the destination of one"), "{errors}");
    assert!(!f.0.join("shared").exists());
}

#[test]
fn store_lock_excludes_a_second_writer() {
    let f = Fixture::new();
    let old = f.seed();
    f.manifest("{}\n");
    let writer = File::create(f.0.join("data/grabbit/.lock")).unwrap();
    writer.lock().unwrap();
    let out = f.run(&["sync"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("grabbit/.lock"));
    f.assert_installed(&old);
}

#[test]
fn sync_preview_reports_local_changes_without_writing() {
    let f = Fixture::new();
    let old = f.seed();
    let config = "github:\n  pending: owner/package\nalpine:\n  packages: {jq: null}\n";
    f.manifest(config);
    let lock_path = f.0.join("config/grabbit/grabbit.lock");
    let before = fs::read(&lock_path).unwrap();
    let out = f.run(&["sync", "--dry-run"]);
    assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    let output = String::from_utf8(out.stdout).unwrap();
    for expected in ["resolve and install pending", "remove demo", "unlink demo", "env alpine: initialize"] {
        assert!(output.contains(expected), "{output}");
    }
    let store = f.0.join("data/grabbit");
    for path in [".lock", ".grabbit-run", "pending", "alpine", "bin.new"] {
        assert!(!store.join(path).exists(), "{path} was created");
    }
    f.assert_installed(&old);
    assert_eq!(fs::read(&lock_path).unwrap(), before);
    assert_eq!(fs::read_to_string(f.0.join("config/grabbit/packages.yaml")).unwrap(), config);
}

#[test]
fn why_traces_an_active_command_and_doctor_detects_a_missing_link() {
    let f = Fixture::new();
    f.seed();
    f.manifest("github:\n  demo: { src: owner/demo, bin: [demo] }\n");
    let why = f.run(&["why", "demo"]);
    assert!(why.status.success(), "{}", String::from_utf8_lossy(&why.stderr));
    assert!(String::from_utf8_lossy(&why.stdout).contains("package demo (locked 1)"));

    let profile = f.0.join("data/grabbit/bin/demo");
    fs::remove_file(&profile).unwrap();
    let doctor = f.run(&["doctor"]);
    assert!(!doctor.status.success());
    let output = String::from_utf8_lossy(&doctor.stdout);
    assert!(output.contains("demo") && output.contains("run grabbit sync"), "{output}");
    assert!(!profile.exists());
    assert!(!f.0.join("data/grabbit/.lock").exists());
}

#[test]
fn run_requires_a_command_after_the_separator() {
    let f = Fixture::new();
    let out = f.run(&["env", "alpine", "run", "--"]);
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("give a command after --"));
    let help = f.run(&["env", "alpine", "run", "--help"]);
    assert!(help.status.success());
    assert!(String::from_utf8_lossy(&help.stdout).contains("-- <COMMAND>"));
}
