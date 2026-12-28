// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #5354 — `enroll --machine-global` asks whether it may write the machine's
//! configuration before it sends its token, and before it asks anybody to approve a
//! pairing. A token that is sent is used up, whatever becomes of the save.

use super::{MACHINE_CONFIG_ADVICE, TokenSource};
use anyhow::{Result, bail};
use roomler_node_core::machine_tree::Seal;
use std::path::Path;

/// An error where this process may not write what the save of the machine's
/// configuration at `path` writes, in words that say what to do, and that nothing was
/// spent.
///
/// The question is put to the seal that the save gives the machine folder and all it
/// writes there, never to the folder as it is: that need not be there yet, an elevated
/// save takes it over where it is another account's, and where anybody may add files
/// to it, a configuration that somebody without these rights adds is not run by the
/// service. So an administrator's own account that was given the folder by hand is
/// refused too, until its prompt is elevated, as the flag's help asks. A question that
/// Windows does not answer refuses nothing: the save asks it again.
pub(super) fn ask(path: &Path, token: &TokenSource<'_>) -> Result<()> {
    match Seal::Private.lets_us_write() {
        Ok(true) => return Ok(()),
        Ok(false) => {}
        Err(e) => {
            tracing::warn!(%e, "enroll: could not ask whether the machine config may be written");
            return Ok(());
        }
    }
    let unspent = match token {
        TokenSource::Given(_) => "the enrollment token is still unused",
        TokenSource::Pair { .. } => "nobody was asked to approve anything",
    };
    bail!(
        "{} is for SYSTEM and Administrators alone to write, and this process has the rights \
         of neither.\n\n{MACHINE_CONFIG_ADVICE}\n\nNothing was enrolled, and {unspent}.",
        path.display()
    );
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use roomler_node_core::machine_tree::test_support::{
        elevated_or_skip, enrolled_tree, program_data,
    };
    use std::io::{Read as _, Write as _};
    use std::sync::mpsc;

    /// The folder a case's child makes its stand-in in.
    const ROOT: &str = "ROOMLERD_TEST_ENROLL_RIGHTS_ROOT";
    /// What a case in a child process says once it has run.
    const CHECKED: &str = "enroll-rights case: checked";
    const TOKEN: &str = "a-single-use-token";

    /// In the child: a folder of the case's own, whose `ProgramData` is the
    /// machine's for this process. In the parent `None`, once the case `name`
    /// has run in a child, which must say it ran.
    fn in_child(name: &str) -> Option<PathBuf> {
        if let Some(root) = std::env::var_os(ROOT) {
            let root = PathBuf::from(root);
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            return Some(root);
        }
        let root = tempfile::tempdir().unwrap();
        let module = module_path!();
        let test = format!(
            "{}::{name}",
            module.split_once("::").map_or(module, |(_, rest)| rest)
        );
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
            .env(ROOT, root.path())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(said.contains(CHECKED), "the child ran the case: {said}");
        None
    }

    /// Run `f` on a thread of its own that has a limited copy of this process's
    /// token: Administrators deny-only, medium integrity.
    fn as_limited<T: Send>(f: impl FnOnce() -> T + Send) -> T {
        use windows_sys::Win32::Security::{ImpersonateLoggedOnUser, RevertToSelf};
        std::thread::scope(|s| {
            s.spawn(|| {
                let token = roomlerd::win_token::restricted_medium_copy().unwrap();
                // SAFETY: a live token this thread holds until it reverts.
                let ok = unsafe { ImpersonateLoggedOnUser(token.raw()) };
                assert_ne!(ok, 0, "{}", std::io::Error::last_os_error());
                let out = f();
                // SAFETY: ends this thread's impersonation.
                unsafe { RevertToSelf() };
                out
            })
            .join()
            .unwrap()
        })
    }

    /// A server that takes every request, says what it got, and enrolls nobody.
    fn server() -> (String, mpsc::Receiver<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (got, asked) = mpsc::channel();
        std::thread::spawn(move || {
            for peer in listener.incoming() {
                let mut peer = peer.unwrap();
                let _ = got.send(request(&mut peer));
                let _ = peer.write_all(
                    b"HTTP/1.1 500 no\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                );
            }
        });
        (url, asked)
    }

    /// One request, whole: its head, and a body as long as that says.
    fn request(peer: &mut std::net::TcpStream) -> String {
        let (mut all, mut part) = (Vec::new(), [0u8; 4096]);
        loop {
            let n = peer.read(&mut part).unwrap_or(0);
            all.extend_from_slice(&part[..n]);
            let text = String::from_utf8_lossy(&all).into_owned();
            let whole = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                let len = head.to_ascii_lowercase();
                let len = len.split_once("content-length:").map_or(0, |(_, rest)| {
                    rest.lines().next().unwrap().trim().parse().unwrap()
                });
                body.len() >= len
            });
            if n == 0 || whole {
                return text;
            }
        }
    }

    /// `enroll` on this thread: its refusal, and the requests the server got.
    fn enroll(
        config: &Path,
        token: TokenSource<'_>,
        machine_global: bool,
    ) -> (String, Vec<String>) {
        let (server, asked) = server();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let done = runtime.block_on(enroll_cmd(
            config,
            EnrollOptions {
                server: &server,
                token,
                machine_name: "lab-1",
                machine_global,
                label: None,
                replace: false,
                ephemeral: false,
                overlay: false,
                one_row: false,
                install_method: None,
                install_scope: None,
            },
        ));
        let refusal = format!("{:#}", done.expect_err("the server enrolls nobody"));
        (refusal, asked.try_iter().collect())
    }

    /// The names in `dir`.
    fn names(dir: &Path) -> Vec<String> {
        let all = std::fs::read_dir(dir).unwrap();
        all.map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect()
    }

    /// Without the rights, on a computer that has no machine folder yet: the
    /// token is not sent, the words say so and what to do, and no folder is made.
    #[test]
    fn without_the_rights_the_token_is_not_sent() {
        let Some(root) = in_child("without_the_rights_the_token_is_not_sent") else {
            return;
        };
        let pd = program_data(&root);
        let (said, asked) =
            as_limited(|| enroll(&root.join("own.toml"), TokenSource::Given(TOKEN), true));
        assert_eq!(asked, Vec::<String>::new(), "the server was asked: {said}");
        for words in [
            "from an elevated prompt",
            "Nothing was enrolled, and the enrollment token is still unused.",
        ] {
            assert!(said.contains(words), "{words:?} is not in: {said}");
        }
        assert_eq!(names(&pd), Vec::<String>::new(), "a folder was made");
        println!("{CHECKED}");
    }

    /// Nor is it on a computer that is enrolled: the machine folder and its
    /// configuration are SYSTEM's and the Administrators'.
    #[test]
    fn without_the_rights_an_enrolled_computer_sends_no_token() {
        const NAME: &str = "without_the_rights_an_enrolled_computer_sends_no_token";
        if std::env::var_os(ROOT).is_none() && !elevated_or_skip(NAME) {
            return;
        }
        let Some(root) = in_child(NAME) else {
            return;
        };
        let tree = enrolled_tree(&root);
        config::save(&tree.config(), &config::test_fixture()).unwrap();
        let before = std::fs::read(tree.config()).unwrap();
        let (said, asked) =
            as_limited(|| enroll(&root.join("own.toml"), TokenSource::Given(TOKEN), true));
        assert_eq!(asked, Vec::<String>::new(), "the server was asked: {said}");
        assert!(said.contains("still unused"), "{said}");
        assert_eq!(std::fs::read(tree.config()).unwrap(), before);
        println!("{CHECKED}");
    }

    /// `--pair` asks no server for a code, so nobody is asked to approve one.
    #[test]
    fn without_the_rights_nobody_is_asked_to_approve() {
        let Some(root) = in_child("without_the_rights_nobody_is_asked_to_approve") else {
            return;
        };
        program_data(&root);
        let pair = TokenSource::Pair { expect_org: None };
        let (said, asked) = as_limited(|| enroll(&root.join("own.toml"), pair, true));
        assert_eq!(asked, Vec::<String>::new(), "the server was asked: {said}");
        assert!(said.contains("from an elevated prompt"), "{said}");
        assert!(said.contains("nobody was asked to approve"), "{said}");
        println!("{CHECKED}");
    }

    /// With the rights the token is sent, as before, whether the computer has a
    /// machine folder or not, and the question leaves nothing behind.
    #[test]
    fn with_the_rights_the_token_is_sent() {
        const NAME: &str = "with_the_rights_the_token_is_sent";
        if std::env::var_os(ROOT).is_none() && !elevated_or_skip(NAME) {
            return;
        }
        let Some(root) = in_child(NAME) else {
            return;
        };
        let pd = program_data(&root);
        let own = root.join("own.toml");
        let send = || {
            let (said, asked) = enroll(&own, TokenSource::Given(TOKEN), true);
            assert_eq!(asked.len(), 1, "{said}");
            assert!(asked[0].contains(TOKEN), "{asked:?}");
            assert!(!said.contains("elevated"), "{said}");
        };
        send();
        assert_eq!(names(&pd), Vec::<String>::new(), "a folder was made");
        let tree = {
            std::fs::remove_dir(&pd).unwrap();
            enrolled_tree(&root)
        };
        let before = names(tree.folder());
        send();
        assert_eq!(names(tree.folder()), before);
        println!("{CHECKED}");
    }

    /// A person's own enrollment takes no such rights, and is asked for none.
    #[test]
    fn an_enrollment_of_a_persons_own_is_sent_without_them() {
        let Some(root) = in_child("an_enrollment_of_a_persons_own_is_sent_without_them") else {
            return;
        };
        program_data(&root);
        let (said, asked) =
            as_limited(|| enroll(&root.join("own.toml"), TokenSource::Given(TOKEN), false));
        assert_eq!(asked.len(), 1, "{said}");
        assert!(asked[0].contains(TOKEN), "{asked:?}");
        println!("{CHECKED}");
    }
}
