//! The only privileged step in a draft edit. Execute a fixed installer in
//! the existing guest, with no project-controlled script, cwd or environment.
use super::*;
use std::collections::HashSet;

#[derive(Deserialize, Serialize)]
#[serde(try_from = "Request")]
pub(crate) struct Packages {
    packages: Vec<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    packages: Vec<String>,
}

impl TryFrom<Request> for Packages {
    type Error = &'static str;

    fn try_from(Request { packages }: Request) -> Result<Self, Self::Error> {
        let mut unique = HashSet::new();
        if !(1..=16).contains(&packages.len())
            || !packages.iter().all(|name| {
                let alnum = |b: u8| b.is_ascii_lowercase() || b.is_ascii_digit();
                (2..=128).contains(&name.len())
                    && alnum(name.as_bytes()[0])
                    && name
                        .bytes()
                        .all(|b| alnum(b) || matches!(b, b'-' | b'+' | b'.'))
                    && !name.ends_with('-')
                    && unique.insert(name)
            })
        {
            return Err("Expected 1–16 distinct Debian package names.");
        }
        Ok(Self { packages })
    }
}

impl Packages {
    fn command(self) -> Vec<String> {
        let mut command = [
            "/usr/bin/env",
            "-i",
            "PATH=/usr/sbin:/usr/bin:/sbin:/bin",
            "HOME=/root",
            "LANG=C",
            "DEBIAN_FRONTEND=noninteractive",
            "chroot",
            "/opt/debian",
            "/bin/sh",
            "-ec",
            include_str!("../../guest/packages.sh"),
            "lumi-packages",
        ]
        .map(String::from)
        .to_vec();
        command.extend(self.packages);
        command
    }
}

pub(super) fn install(rt: &EmbeddedRuntime, name: &str) -> Result<ExitCode> {
    let packages: Packages = serde_json::from_reader(io::stdin().take(4096))?;
    let record = rt.machine_record(name)?.context("Missing draft")?;
    ensure!(
        !record.labels.contains_key("lumi.published")
            && record.network
            && record
                .allowed_cidrs
                .as_deref()
                .unwrap_or_default()
                .is_empty(),
        "Expected an online draft"
    );
    rt.connect_machine(name)?;
    let (code, _, _) = rt.exec_with_options(
        name,
        packages.command(),
        ExecOptions {
            timeout: Some(Duration::from_mins(5)),
            ..Default::default()
        },
    )?;
    // Keep all package manager output, including mirror URLs, inside the VM.
    Ok(ExitCode::from(match code {
        0 | 20 | 21 => code as u8,
        _ => GUEST_REJECTED,
    }))
}

pub(super) fn error(code: i32) -> ProjectError {
    match code {
        20 => ProjectError::Unavailable(
            "Could not refresh the Debian package index. Check network access.",
        ),
        21 => {
            ProjectError::BadRequest("Package unavailable. Check the exact Debian package names.")
        }
        _ => ProjectError::Conflict(
            "Installation failed. Check /var/log/lumi-packages.log in this draft.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_package_names_as_separate_arguments() {
        let valid = json!({"packages":["g++","libssl-dev","python3.11","golang-go"]});
        let list: Packages = serde_json::from_value(valid.clone()).unwrap();
        assert_eq!(serde_json::to_value(&list).unwrap(), valid);
        let command = list.command();
        assert_eq!(
            &command[command.len() - 4..],
            ["g++", "libssl-dev", "python3.11", "golang-go"]
        );
        for input in [
            "",
            "-y",
            "--help",
            "a",
            "curl-",
            "./test.deb",
            "foo:amd64",
            "curl=1",
            "curl/stable",
            "lib*",
            "apt?",
            "curl wget",
            "echo;true",
            "lib\nssl",
            "Çompiler",
            "https://example.com/tool.deb",
        ] {
            assert!(serde_json::from_value::<Packages>(json!({"packages":[input]})).is_err());
        }
        for value in [
            json!({}),
            json!({"packages":[]}),
            json!({"packages":["curl","curl"]}),
            json!({"packages":["rustc"],"command":"anything"}),
            json!({"packages":["rustc"],"project":"other"}),
            json!({"packages":["x".repeat(129)]}),
            json!({"packages":(0..17).map(|i|format!("lib{i}")).collect::<Vec<_>>()}),
        ] {
            assert!(serde_json::from_value::<Packages>(value).is_err());
        }
    }
}
