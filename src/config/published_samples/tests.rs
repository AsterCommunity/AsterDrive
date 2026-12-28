#![expect(
    clippy::arithmetic_side_effects,
    clippy::indexing_slicing,
    clippy::string_slice,
    reason = "test code: a panic fails the test"
)]
use super::{PUBLISHED_SAMPLES, checked_secrets, is_published_sample, refuse_published_samples};
use crate::config::loader::process_environment;

/// The secrets checked, spelled out: one that drops out of the check fails here.
const CHECKED_SECRETS: [(&str, &str); 7] = [
    ("auth.jwt_secret", "ASTER__AUTH__JWT_SECRET"),
    (
        "auth.share_cookie_secret",
        "ASTER__AUTH__SHARE_COOKIE_SECRET",
    ),
    ("auth.direct_link_secret", "ASTER__AUTH__DIRECT_LINK_SECRET"),
    ("auth.mfa_secret_key", "ASTER__AUTH__MFA_SECRET_KEY"),
    (
        "auth.storage_credential_secret_key",
        "ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY",
    ),
    (
        "auth.webdav_auth_cache_secret",
        "ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET",
    ),
    (
        "deployment.internal_proxy_secret",
        "ASTER__DEPLOYMENT__INTERNAL_PROXY_SECRET",
    ),
];

/// A merged configuration as the loader builds one: `file` (TOML) with `variables` over it.
fn merged(file: &str, variables: &[(&str, &str)]) -> config::Config {
    config::Config::builder()
        .add_source(config::File::from_str(file, config::FileFormat::Toml))
        .add_source(
            process_environment().source(Some(
                variables
                    .iter()
                    .map(|&(name, value)| (name.to_owned(), value.to_owned()))
                    .collect(),
            )),
        )
        .build()
        .unwrap()
}

/// `key = value` under its tables, as a configuration file writes it.
fn file_with(key: &str, value: &str) -> String {
    let mut parts: Vec<&str> = key.split('.').collect();
    let name = parts.pop().unwrap();
    let mut table = toml::Table::new();
    table.insert(name.to_owned(), toml::Value::String(value.to_owned()));
    for part in parts.into_iter().rev() {
        let mut parent = toml::Table::new();
        parent.insert(part.to_owned(), toml::Value::Table(table));
        table = parent;
    }
    table.to_string()
}

/// The refusal never shows a sample, in any letter case.
fn assert_no_sample(message: &str) {
    let lowercase = message.to_lowercase();
    for sample in PUBLISHED_SAMPLES {
        assert!(!lowercase.contains(&sample.to_lowercase()), "{message}");
    }
}

#[test]
fn every_secret_is_checked_by_its_key_and_variable() {
    let checked: Vec<(String, String)> = checked_secrets().collect();
    let expected = CHECKED_SECRETS.map(|(key, variable)| (key.to_owned(), variable.to_owned()));
    assert_eq!(checked, expected);
}

#[test]
fn every_secret_with_a_sample_is_refused_from_the_file_and_the_environment() {
    for (key, variable) in CHECKED_SECRETS {
        for sample in PUBLISHED_SAMPLES {
            for configuration in [
                merged(&file_with(key, sample), &[]),
                merged("", &[(variable, sample)]),
            ] {
                let message = refuse_published_samples(&configuration)
                    .unwrap_err()
                    .to_string();
                assert!(
                    message.contains(&format!("{key} ({variable})")),
                    "{message}"
                );
                assert!(
                    message.contains("replace them with random values"),
                    "{message}"
                );
                assert_no_sample(&message);
            }
        }
    }
}

#[test]
fn quotes_whitespace_and_letter_case_do_not_hide_a_sample() {
    for sample in PUBLISHED_SAMPLES {
        let upper = sample.to_uppercase();
        for spelling in [
            format!("\"{sample}\""),
            format!("'{sample}'"),
            format!("\"{sample}"),
            format!("{sample}'"),
            format!("  {sample}\t"),
            format!(" ' {sample} ' "),
            upper.clone(),
            format!("\"{upper}\""),
        ] {
            assert!(is_published_sample(&spelling), "{spelling:?}");
            let configuration = merged("", &[("ASTER__AUTH__JWT_SECRET", &spelling)]);
            assert!(
                refuse_published_samples(&configuration).is_err(),
                "{spelling:?}"
            );
        }
    }
}

#[test]
fn one_refusal_names_every_secret_with_a_sample() {
    let configuration = merged(
        &format!(
            "[auth]\njwt_secret = \"{}\"\n[deployment]\ninternal_proxy_secret = \"{}\"\n",
            PUBLISHED_SAMPLES[0], PUBLISHED_SAMPLES[16]
        ),
        &[("ASTER__AUTH__MFA_SECRET_KEY", PUBLISHED_SAMPLES[3])],
    );
    let message = refuse_published_samples(&configuration)
        .unwrap_err()
        .to_string();
    for (key, variable) in [CHECKED_SECRETS[0], CHECKED_SECRETS[3], CHECKED_SECRETS[6]] {
        assert!(
            message.contains(&format!("{key} ({variable})")),
            "{message}"
        );
    }
    assert_no_sample(&message);
}

#[test]
fn own_values_pass() {
    let own = "f3a91c0e5b7d24869c1e0a3b5d7f9e2c4a6b8d0e1f3a5c7e9b2d4f6a8c0e2b4d";
    let configuration = merged(
        &format!(
            "[auth]\njwt_secret = \"{own}\"\nshare_cookie_secret = \"{own}\"\n\
             direct_link_secret = \"{own}\"\nmfa_secret_key = \"{own}\"\n\
             storage_credential_secret_key = \"{own}\"\nwebdav_auth_cache_secret = \"{own}\"\n\
             [deployment]\ninternal_proxy_secret = \"{own}\"\n"
        ),
        &[],
    );
    refuse_published_samples(&configuration).unwrap();
    // A value that only contains a sample is someone's own value.
    assert!(!is_published_sample("my-change-me-in-production-2"));
    // A real value in the environment replaces a sample in the file.
    let overridden = merged(
        &file_with("auth.jwt_secret", PUBLISHED_SAMPLES[0]),
        &[("ASTER__AUTH__JWT_SECRET", own)],
    );
    refuse_published_samples(&overridden).unwrap();
}

/// Every literal secret value in the docs and deploy files is a sample startup refuses, so no
/// new usable sample can slip into documentation or manifests.
#[test]
fn docs_and_deploy_files_only_show_refused_samples() {
    const SECRET_NAMES: &[&str] = &[
        "jwt_secret",
        "share_cookie_secret",
        "direct_link_secret",
        "mfa_secret_key",
        "storage_credential_secret_key",
        "webdav_auth_cache_secret",
        "internal_proxy_secret",
        "ASTER__AUTH__JWT_SECRET",
        "ASTER__AUTH__SHARE_COOKIE_SECRET",
        "ASTER__AUTH__DIRECT_LINK_SECRET",
        "ASTER__AUTH__MFA_SECRET_KEY",
        "ASTER__AUTH__STORAGE_CREDENTIAL_SECRET_KEY",
        "ASTER__AUTH__WEBDAV_AUTH_CACHE_SECRET",
        "ASTER__DEPLOYMENT__INTERNAL_PROXY_SECRET",
    ];
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut files = Vec::new();
    collect_files(&root.join("docs"), &mut files);
    collect_files(&root.join("deploy"), &mut files);
    files.push(root.join("config.example.toml"));
    let mut scanned = 0usize;
    for file in files {
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        scanned += 1;
        for (line_number, line) in content.lines().enumerate() {
            let trimmed = line.trim();
            if trimmed.starts_with('#') || trimmed.starts_with("//") {
                continue;
            }
            let code = trimmed.split(" #").next().unwrap_or(trimmed).trim();
            for name in SECRET_NAMES {
                let Some(start) = assignment_value_start(code, name) else {
                    continue;
                };
                let value = code[start..]
                    .trim()
                    .trim_matches(['"', '\''])
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(['"', '\'', ',']);
                if value.is_empty() || value.starts_with("$(") || value.starts_with("%(") {
                    continue;
                }
                assert!(
                    is_published_sample(value),
                    "{}:{}: new literal sample `{value}` for `{name}`; add it to \
                     PUBLISHED_SAMPLES or show a command instead",
                    file.display(),
                    line_number + 1
                );
            }
        }
    }
    assert!(
        scanned > 10,
        "docs/deploy scan did not read the expected files"
    );
}

fn assignment_value_start(line: &str, name: &str) -> Option<usize> {
    let mut search = 0;
    while let Some(offset) = line[search..].find(name) {
        let index = search + offset;
        let before_ok = index == 0
            || !line[..index]
                .chars()
                .next_back()
                .is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let after = &line[index + name.len()..];
        let after_trimmed = after.trim_start();
        if before_ok
            && let Some(separator) = after_trimmed.chars().next()
            && (separator == '=' || separator == ':')
        {
            return Some(index + name.len() + (after.len() - after_trimmed.len()) + 1);
        }
        search = index + name.len();
    }
    None
}

fn collect_files(dir: &std::path::Path, files: &mut Vec<std::path::PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if path.file_name().is_some_and(|name| name == "node_modules") {
                continue;
            }
            collect_files(&path, files);
        } else if matches!(
            path.extension().and_then(|extension| extension.to_str()),
            Some("md" | "toml" | "yaml" | "yml" | "txt")
        ) {
            files.push(path);
        }
    }
}
