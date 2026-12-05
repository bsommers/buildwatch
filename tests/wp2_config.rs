//! WP2: config loading and validation, `config check`, token files.

use std::path::Path;

use buildwatch::config::{
    self, CheckLevel, ConfigError, check, load, load_from_str, new_token_file, read_token_file,
};
use buildwatch::model::{AdapterId, HostId, JobClass};
use buildwatch::paths::Paths;

const EXAMPLE: &str = include_str!("../config.example.toml");

/// The commented-out `hosts.toml` example at the bottom of `config.example.toml`.
fn example_hosts() -> String {
    let start = EXAMPLE.find("# hosts.toml example").unwrap();
    EXAMPLE[start..]
        .lines()
        .skip(2)
        .map(|l| l.strip_prefix("# ").unwrap_or(l.trim_start_matches('#')))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn example_parses() {
    let cfg = load_from_str(EXAMPLE, &example_hosts()).unwrap();
    assert_eq!(cfg.recipes["verify"].class, JobClass::Verify);
    assert_eq!(cfg.recipes["verify"].env["CARGO_BUILD_JOBS"], "4");
    assert_eq!(cfg.recipes["release-build"].argv[0], "cargo");
    assert!(cfg.web.bind.ip().is_loopback());
    assert!(!cfg.export.build_tracker.enabled);
    assert_eq!(cfg.hosts.len(), 3);
    let bb = cfg.host(&HostId::new("buildbox").unwrap()).unwrap();
    assert_eq!(bb.id.as_str(), "buildbox", "id filled from the table key");
    assert_eq!(bb.vm_adapters.len(), 3);
    assert!(bb.vm_adapters.contains(&AdapterId::GhaVmRunners));
    let win = cfg.host(&HostId::new("winarm").unwrap()).unwrap();
    assert!(win.monitor_only);
    assert_eq!(win.proxy_jump.as_deref(), Some("mac"));
    assert!(win.path_prepend.is_empty());
    let mac = cfg.host(&HostId::new("mac").unwrap()).unwrap();
    assert_eq!(
        mac.path_prepend,
        ["/opt/homebrew/bin", "/opt/homebrew/sbin", "/usr/local/bin"]
    );
    assert_eq!(mac.win_devvm_name, "win-devvm");
    assert_eq!(bb.gha_runners_vm_name, "gha-runners");
    // Empty files are an empty config.
    assert_eq!(load_from_str("", "").unwrap(), config::Config::default());
}

#[test]
fn repo_paths_resolve() {
    let c = "[repos]\nproj = { buildbox = \"~/src/proj\" }\n";
    let cfg = load_from_str(c, &example_hosts()).unwrap();
    assert_eq!(
        cfg.repo_path("proj", &HostId::new("buildbox").unwrap())
            .unwrap(),
        "~/src/proj"
    );
    assert!(matches!(
        cfg.repo_path("proj", &HostId::new("mac").unwrap()),
        Err(ConfigError::UnknownRepo(_))
    ));
}

fn rejected(config_toml: &str, hosts_toml: &str) -> String {
    match load_from_str(config_toml, hosts_toml) {
        Ok(_) => panic!("accepted:\n{config_toml}\n{hosts_toml}"),
        Err(e) => e.to_string(),
    }
}

#[test]
fn rejects_bad_identifiers_and_references() {
    let r = "class = \"build\"\nargv = [\"true\"]\n";
    // Host ids, recipe and repo names.
    rejected("", "[hosts.\"bad host\"]\nos = \"linux\"\n");
    rejected("", "[hosts.\"-x\"]\nos = \"linux\"\n");
    rejected(&format!("[recipes.\"a;b\"]\n{r}"), "");
    rejected(&format!("[recipes.\"$(x)\"]\n{r}"), "");
    rejected("[repos]\n\"a b\" = {}\n", "");
    // Repo on an unknown host.
    let e = rejected("[repos]\nproj = { ghost = \"~/p\" }\n", "");
    assert!(e.contains("ghost"), "{e}");
    // Templates other than {repo}.
    let e = rejected(
        "[recipes.v]\nclass = \"verify\"\ncwd = \"{home}\"\nargv = [\"x\"]\n",
        "",
    );
    assert!(e.contains("{home}"), "{e}");
    rejected(
        "[recipes.v]\nclass = \"build\"\nargv = [\"x\", \"{cmd}\"]\n",
        "",
    );
    // Bad env keys, empty argv.
    rejected(
        "[recipes.v]\nclass = \"build\"\nargv = [\"x\"]\nenv = { \"A B\" = \"1\" }\n",
        "",
    );
    rejected("[recipes.v]\nclass = \"build\"\nargv = []\n", "");
    // ssh option injection through host fields.
    rejected(
        "",
        "[hosts.a]\nos = \"linux\"\nssh_alias = \"-oProxyCommand=x\"\n",
    );
    rejected("", "[hosts.a]\nos = \"linux\"\nproxy_jump = \"a b\"\n");
    rejected("", "[hosts.a]\nos = \"linux\"\nbuild_slots = 0\n");
    // Unknown fields, hosts in config.toml, non-loopback web bind, bad catalog repo.
    rejected("", "[hosts.a]\nos = \"linux\"\nsurprise = 1\n");
    rejected("[hosts.a]\nos = \"linux\"\n", "");
    rejected("[web]\nbind = \"0.0.0.0:8792\"\n", "");
    rejected("[catalog]\nrepo = \"noslash\"\n", "");
    rejected("[catalog]\nrepo = \"o/r;x\"\n", "");
    // {repo} itself is fine.
    load_from_str(
        "[recipes.v]\nclass = \"verify\"\ncwd = \"{repo}\"\nargv = [\"x\"]\n",
        "",
    )
    .unwrap();
}

#[cfg(unix)]
fn chmod(p: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn setup() -> (tempfile::TempDir, Paths) {
    let t = tempfile::tempdir().unwrap();
    let paths = Paths::new(t.path().join("cfg"), t.path().join("state"));
    std::fs::create_dir_all(&paths.config_dir).unwrap();
    (t, paths)
}

#[test]
fn load_from_disk_and_missing_files() {
    let (_t, paths) = setup();
    assert_eq!(load(&paths).unwrap(), config::Config::default());
    buildwatch::fsutil::write_private_atomic(&paths.config_file(), EXAMPLE.as_bytes()).unwrap();
    buildwatch::fsutil::write_private_atomic(&paths.hosts_file(), example_hosts().as_bytes())
        .unwrap();
    let cfg = load(&paths).unwrap();
    assert_eq!(cfg.hosts.len(), 3);
    let f = check(&paths);
    assert!(f.iter().all(|f| f.level != CheckLevel::Error), "{f:?}");
    assert!(f.iter().any(|f| f.message.contains("3 hosts")), "{f:?}");
}

#[cfg(unix)]
#[test]
fn rejects_group_or_world_readable_files() {
    let (_t, paths) = setup();
    std::fs::write(paths.hosts_file(), example_hosts()).unwrap();
    chmod(&paths.hosts_file(), 0o644);
    assert!(matches!(load(&paths), Err(ConfigError::Permissions { .. })));
    let f = check(&paths);
    assert!(
        f.iter()
            .any(|f| f.level == CheckLevel::Error && f.message.contains("chmod 600")),
        "{f:?}"
    );
    chmod(&paths.hosts_file(), 0o600);
    load(&paths).unwrap();

    std::fs::write(paths.config_file(), EXAMPLE).unwrap();
    chmod(&paths.config_file(), 0o640);
    assert!(matches!(load(&paths), Err(ConfigError::Permissions { .. })));
}

#[test]
fn check_reports_parse_errors() {
    let (_t, paths) = setup();
    buildwatch::fsutil::write_private_atomic(&paths.config_file(), b"[recipes.x\n").unwrap();
    let f = check(&paths);
    assert!(f.iter().any(|f| f.level == CheckLevel::Error), "{f:?}");
}

#[test]
fn token_files() {
    let (_t, paths) = setup();
    let p = paths.token_file();
    new_token_file(&p, false).unwrap();
    let tok = read_token_file(&p).unwrap();
    assert_eq!(tok.expose().len(), 64);
    assert!(tok.expose().bytes().all(|b| b.is_ascii_hexdigit()));
    // Never shown by Debug or Display, nor through the error type.
    let dbg = format!("{tok:?} {tok}");
    assert!(!dbg.contains(tok.expose()), "{dbg}");
    let dbg = format!("{:?}", read_token_file(&p));
    assert!(!dbg.contains(tok.expose()), "{dbg}");

    // Refuses to overwrite without force; force makes a new one.
    assert!(matches!(
        new_token_file(&p, false),
        Err(ConfigError::Token(_))
    ));
    new_token_file(&p, true).unwrap();
    assert_ne!(read_token_file(&p).unwrap(), tok);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        chmod(&p, 0o644);
        assert!(matches!(
            read_token_file(&p),
            Err(ConfigError::Permissions { .. })
        ));
        chmod(&p, 0o600);
    }

    buildwatch::fsutil::write_private_atomic(&p, b"tooshort\n").unwrap();
    assert!(matches!(read_token_file(&p), Err(ConfigError::Token(_))));
    buildwatch::fsutil::write_private_atomic(&p, "z".repeat(64).as_bytes()).unwrap();
    assert!(matches!(read_token_file(&p), Err(ConfigError::Token(_))));
}

#[test]
fn token_file_creates_missing_private_dir() {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().join("new/dir/token");
    new_token_file(&p, false).unwrap();
    assert!(!buildwatch::fsutil::is_group_or_world_accessible(p.parent().unwrap()).unwrap());
}
