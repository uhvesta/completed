//! `tabd secret`: OS keychain credential management (`set`, `check`, `delete`).

use std::io::{self, IsTerminal, Write};
use std::process::{Command, Stdio};

use clap::{Args, Subcommand};

use crate::common::CliError;

const KEYCHAIN_SERVICE: &str = "tabd";

#[derive(Debug, Args)]
pub struct SecretCmd {
    #[command(subcommand)]
    pub action: SecretSubcommand,
}

#[derive(Debug, Subcommand)]
pub enum SecretSubcommand {
    /// Store a secret in the OS keychain (service: "tabd"), reading from stdin.
    Set(SecretNameArgs),
    /// Check whether a secret exists in the OS keychain without printing its value.
    Check(SecretNameArgs),
    /// Delete a secret from the OS keychain.
    Delete(SecretNameArgs),
}

#[derive(Debug, Args)]
pub struct SecretNameArgs {
    /// Account name under OS keychain service `"tabd"` (e.g. `anthropic`).
    pub name: String,
}

struct EchoGuard {
    restore: bool,
}

impl EchoGuard {
    fn disable_if_tty() -> Result<Self, CliError> {
        if !io::stdin().is_terminal() {
            return Ok(Self { restore: false });
        }
        let status = Command::new("stty")
            .arg("-echo")
            .stdin(Stdio::inherit())
            .stdout(Stdio::null())
            .stderr(Stdio::inherit())
            .status()
            .map_err(|err| CliError::io("stty -echo", err))?;
        if !status.success() {
            return Err(CliError::Keychain(format!(
                "failed to disable terminal echo via stty (exit {status})"
            )));
        }
        Ok(Self { restore: true })
    }
}

impl Drop for EchoGuard {
    fn drop(&mut self) {
        if self.restore {
            let _ = Command::new("stty")
                .arg("echo")
                .stdin(Stdio::inherit())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            eprintln!();
        }
    }
}

pub fn run(cmd: SecretCmd) -> Result<i32, CliError> {
    match cmd.action {
        SecretSubcommand::Set(args) => run_set(args),
        SecretSubcommand::Check(args) => run_check(args),
        SecretSubcommand::Delete(args) => run_delete(args),
    }
}

fn validate_name(raw: &str) -> Result<&str, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::Usage("secret name must not be empty".to_owned()));
    }
    Ok(trimmed)
}

fn read_secret_from_stdin(name: &str) -> Result<String, CliError> {
    let is_tty = io::stdin().is_terminal();
    let _guard = EchoGuard::disable_if_tty()?;
    if is_tty {
        eprint!("Enter secret for '{name}' (service: {KEYCHAIN_SERVICE}): ");
        let _ = io::stderr().flush();
    }

    let mut raw = String::new();
    let bytes = io::stdin()
        .read_line(&mut raw)
        .map_err(|err| CliError::io("<stdin>", err))?;
    if bytes == 0 {
        return Err(CliError::Usage(
            "no input received on stdin for secret".to_owned(),
        ));
    }

    let secret = raw.trim_end_matches(&['\r', '\n'][..]).to_owned();
    if secret.is_empty() {
        return Err(CliError::Usage("secret must not be empty".to_owned()));
    }
    Ok(secret)
}

fn run_set(args: SecretNameArgs) -> Result<i32, CliError> {
    let name = validate_name(&args.name)?;
    let secret = read_secret_from_stdin(name)?;
    store_keychain_secret(name, &secret)?;
    println!("Stored secret '{name}' in OS keychain (service: {KEYCHAIN_SERVICE}).");
    Ok(0)
}

fn run_check(args: SecretNameArgs) -> Result<i32, CliError> {
    let name = validate_name(&args.name)?;
    if check_keychain_secret(name)? {
        println!("Secret '{name}' is present in OS keychain (service: {KEYCHAIN_SERVICE}).");
        Ok(0)
    } else {
        eprintln!("Secret '{name}' is not present in OS keychain (service: {KEYCHAIN_SERVICE}).");
        Ok(1)
    }
}

fn run_delete(args: SecretNameArgs) -> Result<i32, CliError> {
    let name = validate_name(&args.name)?;
    delete_keychain_secret(name)?;
    println!("Deleted secret '{name}' from OS keychain (service: {KEYCHAIN_SERVICE}).");
    Ok(0)
}

#[cfg(target_os = "macos")]
fn store_keychain_secret(name: &str, secret: &str) -> Result<(), CliError> {
    let output = Command::new("/usr/bin/security")
        .args([
            "add-generic-password",
            "-U",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            name,
            "-w",
            secret,
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::io("/usr/bin/security", err))?;

    if !output.status.success() {
        return Err(CliError::Keychain(format!(
            "/usr/bin/security add-generic-password failed for '{name}' (exit {})",
            output.status
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn store_keychain_secret(name: &str, secret: &str) -> Result<(), CliError> {
    let label = format!("{KEYCHAIN_SERVICE}: {name}");
    let mut child = Command::new("secret-tool")
        .args([
            "store",
            "--label",
            &label,
            "service",
            KEYCHAIN_SERVICE,
            "account",
            name,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|err| CliError::io("secret-tool", err))?;

    if let Some(mut stdin) = child.stdin.take() {
        stdin
            .write_all(secret.as_bytes())
            .map_err(|err| CliError::io("secret-tool stdin", err))?;
    }
    let output = child
        .wait_with_output()
        .map_err(|err| CliError::io("secret-tool", err))?;
    if !output.status.success() {
        return Err(CliError::Keychain(format!(
            "secret-tool store failed for '{name}' (exit {})",
            output.status
        )));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn store_keychain_secret(_name: &str, _secret: &str) -> Result<(), CliError> {
    Err(CliError::Keychain(
        "OS keychain storage is only supported on macOS and Linux".to_owned(),
    ))
}

#[cfg(target_os = "macos")]
fn check_keychain_secret(name: &str) -> Result<bool, CliError> {
    let output = Command::new("/usr/bin/security")
        .args([
            "find-generic-password",
            "-s",
            KEYCHAIN_SERVICE,
            "-a",
            name,
            "-w",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::io("/usr/bin/security", err))?;

    if !output.status.success() {
        return Ok(false);
    }
    let present = String::from_utf8(output.stdout)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    Ok(present)
}

#[cfg(target_os = "linux")]
fn check_keychain_secret(name: &str) -> Result<bool, CliError> {
    let output = Command::new("secret-tool")
        .args(["lookup", "service", KEYCHAIN_SERVICE, "account", name])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::io("secret-tool", err))?;

    if !output.status.success() {
        return Ok(false);
    }
    let present = String::from_utf8(output.stdout)
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false);
    Ok(present)
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn check_keychain_secret(_name: &str) -> Result<bool, CliError> {
    Err(CliError::Keychain(
        "OS keychain lookup is only supported on macOS and Linux".to_owned(),
    ))
}

#[cfg(target_os = "macos")]
fn delete_keychain_secret(name: &str) -> Result<(), CliError> {
    let output = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", KEYCHAIN_SERVICE, "-a", name])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::io("/usr/bin/security", err))?;

    if !output.status.success() {
        return Err(CliError::Keychain(format!(
            "/usr/bin/security delete-generic-password failed for '{name}' (exit {})",
            output.status
        )));
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn delete_keychain_secret(name: &str) -> Result<(), CliError> {
    let output = Command::new("secret-tool")
        .args(["clear", "service", KEYCHAIN_SERVICE, "account", name])
        .stdin(Stdio::null())
        .output()
        .map_err(|err| CliError::io("secret-tool", err))?;

    if !output.status.success() {
        return Err(CliError::Keychain(format!(
            "secret-tool clear failed for '{name}' (exit {})",
            output.status
        )));
    }
    Ok(())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn delete_keychain_secret(_name: &str) -> Result<(), CliError> {
    Err(CliError::Keychain(
        "OS keychain deletion is only supported on macOS and Linux".to_owned(),
    ))
}
