//! Key and PSK file persistence.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use cs_identity::{IdentityError, KeyKind, Keypair, PreSharedKey};

#[test]
fn save_new_then_load() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("sub/dir/node.key");
    let k = Keypair::generate().unwrap();
    k.save_new(&p, KeyKind::Node).unwrap();
    assert_eq!(Keypair::load(&p, KeyKind::Node).unwrap(), k);
    // No temp files left behind.
    let names: Vec<_> = std::fs::read_dir(p.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names.len(), 1, "{names:?}");
}

#[test]
fn never_overwrites_existing_key() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    let a = Keypair::generate().unwrap();
    a.save_new(&p, KeyKind::Node).unwrap();
    let b = Keypair::generate().unwrap();
    assert!(matches!(
        b.save_new(&p, KeyKind::Node),
        Err(IdentityError::AlreadyExists(_))
    ));
    assert_eq!(Keypair::load(&p, KeyKind::Node).unwrap(), a);
}

#[test]
fn load_or_generate_is_stable() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    let (a, created) = Keypair::load_or_generate(&p, KeyKind::Node).unwrap();
    assert!(created);
    let (b, created) = Keypair::load_or_generate(&p, KeyKind::Node).unwrap();
    assert!(!created);
    assert_eq!(a, b);
}

#[test]
fn load_or_generate_does_not_replace_corrupt_key() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    std::fs::write(&p, b"garbage").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o600)).unwrap();
    }
    assert!(matches!(
        Keypair::load_or_generate(&p, KeyKind::Node),
        Err(IdentityError::Format(_))
    ));
    assert_eq!(std::fs::read(&p).unwrap(), b"garbage");
}

#[cfg(unix)]
#[test]
fn files_are_0600_and_loose_permissions_refused() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    Keypair::generate()
        .unwrap()
        .save_new(&p, KeyKind::Node)
        .unwrap();
    let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert!(matches!(
        Keypair::load(&p, KeyKind::Node),
        Err(IdentityError::InsecurePermissions { mode: 0o644, .. })
    ));
}

/// Runs `icacls` (part of every Windows install) with `args` after the path.
#[cfg(windows)]
fn icacls(p: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("icacls")
        .arg(p)
        .args(args)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    assert!(out.status.success(), "icacls {args:?}: {text}");
    text
}

#[cfg(windows)]
#[test]
fn windows_key_files_get_a_private_dacl() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    Keypair::generate()
        .unwrap()
        .save_new(&p, KeyKind::Node)
        .unwrap();
    // Protected DACL: no inherited entries ("(I)"), just the user and SYSTEM.
    let acl = icacls(&p, &[]);
    assert!(!acl.contains("(I)"), "{acl}");
    let entries = acl.lines().filter(|l| l.contains(":(")).count();
    assert_eq!(entries, 2, "{acl}");
    assert!(Keypair::load(&p, KeyKind::Node).is_ok());
}

#[cfg(windows)]
#[test]
fn windows_broad_acl_entries_are_refused() {
    // Well-known SIDs, so the test does not depend on the system language.
    for sid in ["*S-1-1-0", "*S-1-5-32-545", "*S-1-5-11"] {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("node.key");
        Keypair::generate()
            .unwrap()
            .save_new(&p, KeyKind::Node)
            .unwrap();
        icacls(&p, &["/grant", &format!("{sid}:(R)")]);
        match Keypair::load(&p, KeyKind::Node) {
            Err(IdentityError::InsecureAcl { trustee, .. }) => {
                assert!(trustee.contains(&sid[1..]), "{sid}: {trustee}");
            }
            other => panic!("{sid}: expected InsecureAcl, got {other:?}"),
        }
        let psk = dir.path().join("swarm.key");
        PreSharedKey::generate().unwrap().save_new(&psk).unwrap();
        icacls(&psk, &["/grant", &format!("{sid}:(R)")]);
        assert!(matches!(
            PreSharedKey::load(&psk),
            Err(IdentityError::InsecureAcl { .. })
        ));
    }
}

#[cfg(windows)]
#[test]
fn windows_inherited_profile_acl_is_accepted() {
    // A key written by an older version (or copied in) inherits the ACL of
    // the user's temp directory: the user, SYSTEM and Administrators.
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("node.key");
    let k = Keypair::generate().unwrap();
    k.save_new(&p, KeyKind::Node).unwrap();
    let copy = dir.path().join("copy.key");
    std::fs::write(&copy, std::fs::read(&p).unwrap()).unwrap();
    assert_eq!(Keypair::load(&copy, KeyKind::Node).unwrap(), k);
}

#[test]
fn psk_file_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("swarm.key");
    let k = PreSharedKey::generate().unwrap();
    k.save_new(&p).unwrap();
    assert_eq!(PreSharedKey::load(&p).unwrap(), k);
    let text = std::fs::read_to_string(&p).unwrap();
    assert!(text.starts_with("/key/swarm/psk/1.0.0/\n/base16/\n"));
    assert!(PreSharedKey::generate().unwrap().save_new(&p).is_err());
}
