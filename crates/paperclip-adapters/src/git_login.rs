//! A login for git at GitHub (P36; TS `services/git-credentials.ts`). It is
//! in the environment of one git process and nowhere else: not in an address,
//! an argument, a setting or a file.

/// Read by the helper.
const TOKEN: &str = "PAPERCLIP_GIT_TOKEN";
/// Git asks it with what it needs a login for. It answers for GitHub over
/// https alone, also when an address was changed on the way.
const HELPER: &str = "!f() { host=; safe=; while IFS= read -r line && [ -n \"$line\" ]; do \
     case \"$line\" in host=github.com) host=1;; protocol=https) safe=1;; esac; done; \
     if [ \"$1\" = get ] && [ -n \"$host\" ] && [ -n \"$safe\" ]; then \
     printf 'username=x-access-token\\npassword=%s\\n' \"$PAPERCLIP_GIT_TOKEN\"; fi; }; f";

#[derive(Clone, PartialEq, Eq)]
pub struct Login {
    address: String,
    token: String,
}

impl std::fmt::Debug for Login {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Login")
            .field("address", &self.address)
            .finish_non_exhaustive()
    }
}

impl Login {
    /// For the repository of this address.
    pub fn new(address: &str, token: &str) -> Self {
        Self {
            address: address.to_owned(),
            token: token.to_owned(),
        }
    }

    pub fn address(&self) -> &str {
        &self.address
    }

    /// What git has in its environment.
    pub(crate) fn variables(&self) -> Vec<(&'static str, &str)> {
        vec![
            (TOKEN, &*self.token),
            ("GIT_CONFIG_COUNT", "3"),
            // No other helper.
            ("GIT_CONFIG_KEY_0", "credential.helper"),
            ("GIT_CONFIG_VALUE_0", ""),
            ("GIT_CONFIG_KEY_1", "credential.https://github.com.helper"),
            ("GIT_CONFIG_VALUE_1", HELPER),
            // The name was asked of GitHub just before.
            ("GIT_CONFIG_KEY_2", "http.followRedirects"),
            ("GIT_CONFIG_VALUE_2", "false"),
        ]
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::io::Write;
    use std::process::{Command, Stdio};

    use super::*;

    #[test]
    fn git_gets_the_login_for_github_alone() {
        let login = Login::new("https://github.com/acme/site", "ghu_word");
        assert!(!format!("{login:?}").contains("ghu_word"));
        for (asked, known) in [
            ("protocol=https\nhost=github.com\n\n", true),
            ("protocol=http\nhost=github.com\n\n", false),
            ("protocol=https\nhost=github.com.example.test\n\n", false),
            ("protocol=https\nhost=github.com:8443\n\n", false),
            (
                "protocol=https\nhost=example.test\npath=github.com\n\n",
                false,
            ),
        ] {
            let mut git = Command::new("git")
                .args(["credential", "fill"])
                .env("GIT_CONFIG_GLOBAL", "/dev/null")
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_TERMINAL_PROMPT", "0")
                .env("GIT_ASKPASS", "")
                .envs(login.variables())
                .current_dir(std::env::temp_dir())
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .spawn()
                .unwrap();
            let mut stdin = git.stdin.take().unwrap();
            stdin.write_all(asked.as_bytes()).unwrap();
            drop(stdin);
            let said = git.wait_with_output().unwrap().stdout;
            let said = String::from_utf8(said).unwrap();
            assert_eq!(said.contains("password=ghu_word\n"), known, "{asked}");
        }
    }
}
