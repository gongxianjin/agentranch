//! Skill ZIP bundle validation (T7 phase 1). The bundle is untrusted input
//! from a desktop upload: every entry is validated before a single byte is
//! stored, and every rejection carries one stable code so the UI can say why.
//! Format source: skill-hub (`SKILL.md` frontmatter `name`/`description`,
//! optional `scripts/`, `EVIDENCE.md`).
use agentranch::core::skill_package::{SkillClass, parse_zip};

// ---- minimal ZIP writer -------------------------------------------------

struct Entry<'a> {
    name: &'a str,
    data: &'a [u8],
    /// 0 = stored, 8 = deflate.
    method: u16,
    flags: u16,
    /// Unix mode in the high 16 bits of the external attributes.
    mode: u32,
    /// Override the declared uncompressed size (bomb / lying-header cases).
    declared_size: Option<u32>,
}

fn entry<'a>(name: &'a str, data: &'a [u8]) -> Entry<'a> {
    Entry { name, data, method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }
}

fn deflated<'a>(name: &'a str, data: &'a [u8]) -> Entry<'a> {
    Entry { name, data, method: 8, flags: 0x0800, mode: 0o100_644, declared_size: None }
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = flate2::Crc::new();
    crc.update(data);
    crc.sum()
}

fn deflate(data: &[u8]) -> Vec<u8> {
    use flate2::write::DeflateEncoder;
    use std::io::Write;
    let mut encoder = DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn build(entries: &[Entry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for item in entries {
        let payload = if item.method == 8 { deflate(item.data) } else { item.data.to_vec() };
        let size = item.declared_size.unwrap_or(item.data.len() as u32);
        let offset = out.len() as u32;
        out.extend_from_slice(&0x0403_4b50_u32.to_le_bytes());
        out.extend_from_slice(&20_u16.to_le_bytes()); // version needed
        out.extend_from_slice(&item.flags.to_le_bytes());
        out.extend_from_slice(&item.method.to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // time
        out.extend_from_slice(&0x21_u16.to_le_bytes()); // date (1980-01-01)
        out.extend_from_slice(&crc32(item.data).to_le_bytes());
        out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(item.name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0_u16.to_le_bytes()); // extra
        out.extend_from_slice(item.name.as_bytes());
        out.extend_from_slice(&payload);

        central.extend_from_slice(&0x0201_4b50_u32.to_le_bytes());
        central.extend_from_slice(&0x0314_u16.to_le_bytes()); // made by unix
        central.extend_from_slice(&20_u16.to_le_bytes());
        central.extend_from_slice(&item.flags.to_le_bytes());
        central.extend_from_slice(&item.method.to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes());
        central.extend_from_slice(&0x21_u16.to_le_bytes());
        central.extend_from_slice(&crc32(item.data).to_le_bytes());
        central.extend_from_slice(&(payload.len() as u32).to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(item.name.len() as u16).to_le_bytes());
        central.extend_from_slice(&0_u16.to_le_bytes()); // extra
        central.extend_from_slice(&0_u16.to_le_bytes()); // comment
        central.extend_from_slice(&0_u16.to_le_bytes()); // disk start
        central.extend_from_slice(&0_u16.to_le_bytes()); // internal attrs
        central.extend_from_slice(&(item.mode << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(item.name.as_bytes());
    }
    let central_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(&0x0605_4b50_u32.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // disk
    out.extend_from_slice(&0_u16.to_le_bytes()); // disk with central
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&central_offset.to_le_bytes());
    out.extend_from_slice(&0_u16.to_le_bytes()); // comment
    out
}

fn skill_md(name: &str, description: &str) -> String {
    format!("---\nname: {name}\ndescription: {description}\n---\n\n# {name}\n\nUse this skill.\n")
}

fn valid_bundle(name: &str) -> Vec<u8> {
    let md = skill_md(name, "演示技能");
    let script = b"#!/bin/sh\necho hello\n";
    build(&[
        Entry { name: Box::leak(format!("{name}/SKILL.md").into_boxed_str()), data: Box::leak(md.into_bytes().into_boxed_slice()), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: Box::leak(format!("{name}/scripts/run.sh").into_boxed_str()), data: script, method: 0, flags: 0x0800, mode: 0o100_755, declared_size: None },
        Entry { name: Box::leak(format!("{name}/EVIDENCE.md").into_boxed_str()), data: b"ran once\n", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ])
}

fn code(error: &agentranch::core::skill_package::SkillError) -> &'static str {
    error.code
}

// ---- the matrix ---------------------------------------------------------

#[test]
fn valid_bundle_yields_name_description_files_and_public_class() {
    let bundle = parse_zip(&valid_bundle("demo-skill")).unwrap();
    assert_eq!(bundle.name, "demo-skill");
    assert_eq!(bundle.description, "演示技能");
    assert_eq!(bundle.class, SkillClass::Public);
    let mut paths: Vec<&str> = bundle.files.iter().map(|file| file.path.as_str()).collect();
    paths.sort();
    assert_eq!(paths, ["EVIDENCE.md", "SKILL.md", "scripts/run.sh"]);
    let script = bundle.files.iter().find(|file| file.path == "scripts/run.sh").unwrap();
    assert_eq!(script.bytes, b"#!/bin/sh\necho hello\n");
    assert!(script.executable, "unix 0755 must be preserved as executable");
}

#[test]
fn deflated_entries_are_supported() {
    let md = skill_md("zip-skill", "deflated entry");
    let body = "x".repeat(4096);
    let raw = build(&[
        Entry { name: "zip-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "zip-skill/assets/big.txt", data: body.as_bytes(), method: 8, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ]);
    let bundle = parse_zip(&raw).unwrap();
    let big = bundle.files.iter().find(|file| file.path == "assets/big.txt").unwrap();
    assert_eq!(big.bytes.len(), 4096);
}

#[test]
fn structural_rejections_are_stable_codes() {
    let md = skill_md("demo-skill", "d");
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("not a zip", b"definitely not a zip file".to_vec()),
        ("empty", Vec::new()),
        ("truncated", valid_bundle("demo-skill")[..40].to_vec()),
    ];
    for (label, raw) in cases {
        let error = parse_zip(&raw).unwrap_err();
        assert_eq!(code(&error), "bad_zip", "{label}: {error:?}");
    }
    // two top-level directories
    let raw = build(&[
        Entry { name: "a/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "b/extra.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "mixed_roots");
    // a top-level file is not a bundle root
    let raw = build(&[Entry { name: "README.md", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "mixed_roots");
    // missing SKILL.md
    let raw = build(&[Entry { name: "demo-skill/other.md", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "missing_skill_md");
}

#[test]
fn unsafe_paths_and_links_are_rejected() {
    let md = skill_md("demo-skill", "d");
    for (label, name) in [
        ("parent", "demo-skill/../escape.md"),
        ("absolute", "/etc/passwd"),
        ("backslash", "demo-skill/a\\b.md"),
        ("nul", "demo-skill/a\u{0}b.md"),
    ] {
        let raw = build(&[
            Entry { name: "placeholder/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
            Entry { name, data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        ]);
        let error = parse_zip(&raw).unwrap_err();
        assert_eq!(code(&error), "unsafe_path", "{label}: {error:?}");
    }
    // symlink entry: unix mode 0o120777
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/link", data: b"/etc/passwd", method: 0, flags: 0x0800, mode: 0o120_777, declared_size: None },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "symlink");
    // encrypted flag
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0801, mode: 0o100_644, declared_size: None },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "encrypted");
    // duplicate path
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "duplicate_path");
}

#[test]
fn size_bounds_hold_before_any_allocation() {
    let md = skill_md("demo-skill", "d");
    // declared single file above 2 MiB
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/big.bin", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(3 * 1024 * 1024) },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "file_too_large");
    // declared total above 8 MiB across entries
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/a.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(2 * 1024 * 1024) },
        Entry { name: "demo-skill/b.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(2 * 1024 * 1024) },
        Entry { name: "demo-skill/c.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(2 * 1024 * 1024) },
        Entry { name: "demo-skill/d.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(2 * 1024 * 1024) },
        Entry { name: "demo-skill/e.txt", data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: Some(2 * 1024 * 1024) },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "total_too_large");
    // a lying header: declares 1024 bytes but inflates to 90 KiB
    let inflated = vec![b'a'; 90 * 1024];
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/bomb.txt", data: &inflated, method: 8, flags: 0x0800, mode: 0o100_644, declared_size: Some(1024) },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "size_mismatch");
    // entry count bound
    let mut entries = vec![Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }];
    let names: Vec<String> = (0..256).map(|index| format!("demo-skill/f{index}.txt")).collect();
    for name in &names {
        entries.push(Entry { name, data: b"x", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None });
    }
    assert_eq!(code(&parse_zip(&build(&entries)).unwrap_err()), "entry_count");
}

#[test]
fn frontmatter_must_agree_with_the_directory_and_the_path_whitelist() {
    for (label, dir, md_name) in [
        ("mismatch", "demo-skill", "other-skill"),
        ("uppercase", "Demo-Skill", "Demo-Skill"),
        ("leading-dash", "-demo", "-demo"),
        ("underscore", "demo_skill", "demo_skill"),
    ] {
        let md = skill_md(md_name, "d");
        let raw = build(&[Entry { name: Box::leak(format!("{dir}/SKILL.md").into_boxed_str()), data: Box::leak(md.into_bytes().into_boxed_slice()), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
        let error = parse_zip(&raw).unwrap_err();
        assert!(["bad_name", "mixed_roots"].contains(&code(&error)), "{label}: {error:?}");
    }
    // executables and unknown extensions never enter a skill bundle
    let md = skill_md("demo-skill", "d");
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/tool.exe", data: b"MZ", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "bad_extension");
    // description bound (1025 bytes)
    let long = skill_md("demo-skill", &"d".repeat(1025));
    let raw = build(&[Entry { name: "demo-skill/SKILL.md", data: long.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "bad_description");
    // empty description
    let empty = skill_md("demo-skill", "");
    let raw = build(&[Entry { name: "demo-skill/SKILL.md", data: empty.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "bad_description");
    // missing frontmatter
    let raw = build(&[Entry { name: "demo-skill/SKILL.md", data: b"# no frontmatter\n", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None }]);
    assert_eq!(code(&parse_zip(&raw).unwrap_err()), "missing_frontmatter");
}

#[test]
fn secrets_mark_the_bundle_private() {
    let secret_shapes: [&str; 5] = [
        "-----BEGIN RSA PRIVATE KEY-----\nMIIE...\n-----END RSA PRIVATE KEY-----\n",
        "token = \"ghp_0123456789abcdefghijklmnopqrstuvwxyz\"\n",
        "host 192.168.1.20 port 22\n",
        "scp id_rsa ~/.ssh/id_rsa\n",
        "10.1.2.3 is the build host\n",
    ];
    for (index, body) in secret_shapes.iter().enumerate() {
        let md = skill_md("demo-skill", "d");
        let raw = build(&[
            Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
            Entry { name: "demo-skill/notes.txt", data: body.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        ]);
        let bundle = parse_zip(&raw).unwrap();
        assert_eq!(bundle.class, SkillClass::Private, "case {index} must be classified private");
    }
    // a public IPv4 and the word "skill" are not secrets
    let md = skill_md("demo-skill", "d");
    let raw = build(&[
        Entry { name: "demo-skill/SKILL.md", data: md.as_bytes(), method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
        Entry { name: "demo-skill/notes.txt", data: b"see https://example.com/8.8.8.8 and skill docs\n", method: 0, flags: 0x0800, mode: 0o100_644, declared_size: None },
    ]);
    assert_eq!(parse_zip(&raw).unwrap().class, SkillClass::Public);
}
