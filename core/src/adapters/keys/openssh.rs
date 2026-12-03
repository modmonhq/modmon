//! This device's key files, made and changed with OpenSSH's own
//! `ssh-keygen`. mm never reads `~/.ssh`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;

use zeroize::Zeroizing;

use super::askpass::Askpass;
use crate::app::ports::{KeyFileFacts, KeyFiles, NewKeyProtection};
use crate::domain::error::MmError;
use crate::domain::key::{
    KeyAlgorithm, KeyPassphrase, KeyVersion, PrivateKeyHeader, openssh_version,
};

/// The rounds of the key-derivation function that turns the passphrase
/// into the key's cipher key. Rounds make a guessable passphrase costly to
/// try; mm's passphrase is 256 random bits, which nothing can try, and
/// every connection pays for the rounds (150 ms at OpenSSH's default 16).
const KDF_ROUNDS: &str = "1";

/// The first OpenSSH that takes a passphrase from a helper while a
/// terminal is attached (`SSH_ASKPASS_REQUIRE`).
const ASKPASS_SINCE: (u32, u32) = (8, 4);

pub struct OpenSshKeyFiles {
    /// Where the passphrase helper keeps its pipes: `MM_HOME/run`.
    run_directory: PathBuf,
    keygen_program: PathBuf,
    ssh_program: PathBuf,
    version: OnceLock<Option<(u32, u32)>>,
}

impl OpenSshKeyFiles {
    #[must_use]
    pub fn new(run_directory: PathBuf) -> Self {
        Self::with_programs(run_directory, "ssh-keygen".into(), "ssh".into())
    }

    /// With `ssh-keygen` and `ssh` at the given paths.
    #[must_use]
    pub fn with_programs(run_directory: PathBuf, keygen: PathBuf, ssh: PathBuf) -> Self {
        Self {
            run_directory,
            keygen_program: keygen,
            ssh_program: ssh,
            version: OnceLock::new(),
        }
    }

    /// `(major, minor)` of the OpenSSH installed here, as `ssh -V` says.
    fn openssh(&self) -> Option<(u32, u32)> {
        *self.version.get_or_init(|| {
            let output = Command::new(&self.ssh_program)
                .arg("-V")
                .stdin(Stdio::null())
                .output();
            match output {
                Ok(output) => openssh_version(&String::from_utf8_lossy(&output.stderr)),
                Err(error) => {
                    tracing::debug!(%error, "could not ask ssh for its version");
                    None
                }
            }
        })
    }

    fn keygen(
        &self,
        configure: impl FnOnce(&mut Command),
        askpass: Option<&Askpass>,
        stdin: Stdio,
    ) -> Result<(), MmError> {
        let mut command = Command::new(&self.keygen_program);
        command.env("LC_ALL", "C");
        configure(&mut command);
        if let Some(askpass) = askpass {
            command.envs(askpass.environment());
        }
        let output = command
            .stdin(stdin)
            .output()
            .map_err(|source| MmError::ProcessSpawn {
                program: "ssh-keygen".to_owned(),
                source,
            })?;
        if output.status.success() {
            return Ok(());
        }
        Err(MmError::Environment {
            message: format!(
                "ssh-keygen failed: {}",
                crate::domain::error::printed(String::from_utf8_lossy(&output.stderr).trim())
            ),
        })
    }
}

/// `path.pub`, whatever extension `path` has.
fn public_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".pub");
    path.with_file_name(name)
}

/// `path.version`: the generation of the key at `path` and when mm made it.
fn version_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".version");
    path.with_file_name(name)
}

fn modified_unix_ms(path: &Path) -> Option<i64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    let elapsed = modified.duration_since(std::time::UNIX_EPOCH).ok()?;
    i64::try_from(elapsed.as_millis()).ok()
}

/// `path.previous.pub`: the public keys the key at `path` replaced, one
/// line each.
fn replaced_path(path: &Path) -> PathBuf {
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_default();
    name.push(".previous.pub");
    path.with_file_name(name)
}

fn read(path: &Path) -> Result<Option<Zeroizing<String>>, MmError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(Some(Zeroizing::new(text))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(MmError::Io {
            context: format!("reading {}", path.display()),
            source,
        }),
    }
}

impl KeyFiles for OpenSshKeyFiles {
    fn inspect(&self, path: &Path) -> Result<Option<KeyFileFacts>, MmError> {
        let public = public_path(path);
        let Some(private) = read(path)? else {
            return match read(&public)? {
                None => Ok(None),
                Some(_) => Err(MmError::State {
                    message: format!(
                        "{} exists and its private key {} does not; delete the public file to start over",
                        public.display(),
                        path.display()
                    ),
                }),
            };
        };
        let header = PrivateKeyHeader::parse(&private).ok_or_else(|| MmError::Security {
            message: format!("{} is not an OpenSSH private key", path.display()),
        })?;
        // The line beside the key carries the comment; the key file is the
        // authority on the key itself.
        let derived = header.public_line();
        let public_key = read(&public)?
            .map(|line| line.trim().to_owned())
            .filter(|line| {
                line.split_whitespace()
                    .take(2)
                    .collect::<Vec<_>>()
                    .join(" ")
                    == derived
            })
            .unwrap_or_else(|| derived.clone());
        let parsed = crate::domain::host_policy::parse_public_key(&public_key)
            .map_err(|message| MmError::Security { message })?;
        let algorithm =
            KeyAlgorithm::from_ssh_name(&parsed.algorithm).ok_or_else(|| MmError::Security {
                message: format!("{} is not a key type mm manages", path.display()),
            })?;
        let version = read(&version_path(path))?.and_then(|text| {
            serde_json::from_str::<KeyVersion>(&text)
                .inspect_err(|error| {
                    tracing::warn!(%error, path = %path.display(), "ignoring a key version record mm cannot read");
                })
                .ok()
        });
        Ok(Some(KeyFileFacts {
            public_key,
            fingerprint: parsed.fingerprint,
            encrypted: header.encrypted,
            security_key: header.is_security_key(),
            algorithm,
            version,
            modified_unix_ms: modified_unix_ms(path),
        }))
    }

    fn cannot_protect(&self) -> Option<String> {
        match self.openssh() {
            Some(version) if version < ASKPASS_SINCE => Some(format!(
                "OpenSSH {}.{} is installed, and using an encrypted key with nobody present needs {}.{} or newer",
                version.0, version.1, ASKPASS_SINCE.0, ASKPASS_SINCE.1
            )),
            _ => None,
        }
    }

    fn cannot_make(&self, algorithm: KeyAlgorithm) -> Option<String> {
        if !algorithm.needs_version_check() {
            return None;
        }
        algorithm.openssh_gap("this device", self.openssh())
    }

    fn record_version(&self, path: &Path, version: &KeyVersion) -> Result<(), MmError> {
        let file = version_path(path);
        let text = serde_json::to_string(version).map_err(|error| MmError::State {
            message: format!("recording the version of {}: {error}", path.display()),
        })?;
        std::fs::write(&file, text + "\n").map_err(|source| MmError::Io {
            context: format!("writing {}", file.display()),
            source,
        })
    }

    fn new_passphrase(&self) -> Result<KeyPassphrase, MmError> {
        let mut bytes = Zeroizing::new([0_u8; 32]);
        getrandom::fill(bytes.as_mut_slice()).map_err(|error| MmError::Security {
            message: format!("the system's random source failed: {error}"),
        })?;
        Ok(KeyPassphrase::from_random(&bytes))
    }

    fn generate_as(
        &self,
        algorithm: KeyAlgorithm,
        path: &Path,
        comment: &str,
        protection: NewKeyProtection<'_>,
    ) -> Result<(), MmError> {
        if let Some(gap) = self.cannot_make(algorithm) {
            return Err(MmError::Environment {
                message: format!(
                    "mm cannot make a {algorithm} key here: {gap}. Upgrade OpenSSH, or make a {} key",
                    KeyAlgorithm::FALLBACK
                ),
            });
        }
        if path.exists() || public_path(path).exists() {
            return Err(MmError::Environment {
                message: format!("{} already exists", path.display()),
            });
        }
        let directory = path.parent().ok_or_else(|| MmError::State {
            message: "a key has no directory".to_owned(),
        })?;
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
        builder.create(directory).map_err(|source| MmError::Io {
            context: format!("creating {}", directory.display()),
            source,
        })?;
        let askpass = match protection {
            NewKeyProtection::Passphrase(passphrase) => Some(Askpass::serve(
                &self.run_directory,
                None,
                Some(passphrase.clone()),
            )?),
            NewKeyProtection::SecurityKey | NewKeyProtection::None => None,
        };
        let security_key = matches!(protection, NewKeyProtection::SecurityKey);
        self.keygen(
            |command| {
                command.args(["-q", "-t"]);
                command.arg(if security_key {
                    KeyAlgorithm::Ed25519Sk.keygen_type()
                } else {
                    algorithm.keygen_type()
                });
                if askpass.is_some() {
                    // With no -N, ssh-keygen asks for the passphrase, and
                    // the helper answers.
                    command.args(["-a", KDF_ROUNDS]);
                } else {
                    command.args(["-N", ""]);
                }
                command.arg("-C").arg(comment).arg("-f").arg(path);
            },
            askpass.as_ref(),
            // A security key asks for a touch, and sometimes a PIN.
            if security_key {
                Stdio::inherit()
            } else {
                Stdio::null()
            },
        )
    }

    fn encrypt(
        &self,
        path: &Path,
        old: Option<&KeyPassphrase>,
        new: &KeyPassphrase,
    ) -> Result<(), MmError> {
        let askpass = Askpass::serve(&self.run_directory, old.cloned(), Some(new.clone()))?;
        self.keygen(
            |command| {
                command.args(["-p", "-q", "-a", KDF_ROUNDS, "-f"]).arg(path);
            },
            Some(&askpass),
            Stdio::null(),
        )
    }

    fn replace(&self, staged: &Path, path: &Path) -> Result<(), MmError> {
        for (from, to) in [
            (staged.to_path_buf(), path.to_path_buf()),
            (public_path(staged), public_path(path)),
        ] {
            std::fs::rename(&from, &to).map_err(|source| MmError::Io {
                context: format!("moving {} to {}", from.display(), to.display()),
                source,
            })?;
        }
        let (from, to) = (version_path(staged), version_path(path));
        match std::fs::rename(&from, &to) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                match std::fs::remove_file(&to) {
                    Ok(()) => Ok(()),
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(source) => Err(MmError::Io {
                        context: format!("deleting {}", to.display()),
                        source,
                    }),
                }
            }
            Err(source) => Err(MmError::Io {
                context: format!("moving {} to {}", from.display(), to.display()),
                source,
            }),
        }
    }

    fn delete(&self, path: &Path) -> Result<(), MmError> {
        for file in [path.to_path_buf(), public_path(path), version_path(path)] {
            match std::fs::remove_file(&file) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(source) => {
                    return Err(MmError::Io {
                        context: format!("deleting {}", file.display()),
                        source,
                    });
                }
            }
        }
        Ok(())
    }

    fn replaced(&self, path: &Path) -> Result<Vec<String>, MmError> {
        Ok(read(&replaced_path(path))?
            .map(|text| {
                text.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default())
    }

    fn remember_replaced(&self, path: &Path, public_key: &str) -> Result<(), MmError> {
        let mut lines = self.replaced(path)?;
        lines.push(public_key.trim().to_owned());
        let file = replaced_path(path);
        std::fs::write(&file, lines.join("\n") + "\n").map_err(|source| MmError::Io {
            context: format!("writing {}", file.display()),
            source,
        })
    }

    fn forget_replaced(&self, path: &Path) -> Result<(), MmError> {
        let file = replaced_path(path);
        match std::fs::remove_file(&file) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(source) => Err(MmError::Io {
                context: format!("deleting {}", file.display()),
                source,
            }),
        }
    }
}
