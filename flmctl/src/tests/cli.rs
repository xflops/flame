/*
Copyright 2023 The Flame Authors.
Licensed under the Apache License, Version 2.0 (the "License");
you may not use this file except in compliance with the License.
You may obtain a copy of the License at
    http://www.apache.org/licenses/LICENSE-2.0
Unless required by applicable law or agreed to in writing, software
distributed under the License is distributed on an "AS IS" BASIS,
WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
See the License for the specific language governing permissions and
limitations under the License.
*/

use super::*;

fn close_ids(args: &[&str]) -> Vec<String> {
    let cli = Cli::try_parse_from(std::iter::once("flmctl").chain(args.iter().copied())).unwrap();
    match cli.command {
        Some(Commands::Close { session }) => session,
        _ => panic!("not a close command"),
    }
}

#[test]
fn close_takes_ids_separated_by_commas_spaces_or_repeated_flags() {
    let expected = ["a", "b", "c"];
    assert_eq!(close_ids(&["close", "-s", "a,b,c"]), expected);
    assert_eq!(close_ids(&["close", "-s", "a", "b", "c"]), expected);
    assert_eq!(close_ids(&["close", "-s", "a", "-s", "b,c"]), expected);
}

#[test]
fn close_requires_a_session() {
    assert!(Cli::try_parse_from(["flmctl", "close"]).is_err());
    assert!(Cli::try_parse_from(["flmctl", "close", "-s"]).is_err());
}

fn delete_selection(args: &[&str]) -> (Option<Vec<String>>, Option<Vec<String>>) {
    let cli = Cli::try_parse_from(std::iter::once("flmctl").chain(args.iter().copied())).unwrap();
    match cli.command {
        Some(Commands::Delete { session, node, .. }) => (session, node),
        _ => panic!("not a delete command"),
    }
}

#[test]
fn delete_requires_one_kind_of_selection() {
    assert!(Cli::try_parse_from(["flmctl", "delete"]).is_err());
    for args in [
        vec!["flmctl", "delete", "-s", "-n"],
        vec!["flmctl", "delete", "-s", "session-a", "-n", "worker-a"],
        vec!["flmctl", "delete", "--node", "worker-a", "--session"],
    ] {
        assert!(Cli::try_parse_from(args).is_err());
    }
}

#[test]
fn delete_selects_all_closed_sessions_or_all_not_ready_nodes() {
    assert_eq!(delete_selection(&["delete", "-s"]), (Some(vec![]), None));
    assert_eq!(
        delete_selection(&["delete", "--session"]),
        (Some(vec![]), None)
    );
    assert_eq!(delete_selection(&["delete", "-n"]), (None, Some(vec![])));
    assert_eq!(
        delete_selection(&["delete", "--node"]),
        (None, Some(vec![]))
    );
}

#[test]
fn delete_accepts_session_and_node_ids_with_the_same_syntax() {
    for (short, long) in [("-s", "--session"), ("-n", "--node")] {
        let expected: Option<Vec<String>> = Some(vec!["a".into(), "b".into(), "c".into()]);
        for values in [
            vec!["delete", short, "a,b,c"],
            vec!["delete", long, "a", "b", "c"],
            vec!["delete", short, "a", short, "b,c"],
        ] {
            let (sessions, nodes) = delete_selection(&values);
            if short == "-s" {
                assert_eq!((sessions, nodes), (expected.clone(), None));
            } else {
                assert_eq!((sessions, nodes), (None, expected.clone()));
            }
        }
    }
}

#[test]
fn delete_selects_one_numbered_page() {
    let cli =
        Cli::try_parse_from(["flmctl", "delete", "-s", "--limit", "20", "--number", "3"]).unwrap();
    match cli.command {
        Some(Commands::Delete { limit, number, .. }) => assert_eq!((limit, number), (20, 3)),
        _ => panic!("expected delete"),
    }
}

#[test]
fn create_volume_uses_fsm_defaults_and_parses_capacity() {
    let cli = Cli::try_parse_from([
        "flmctl",
        "create",
        "--volume",
        "media",
        "--capacity",
        "1GiB",
    ])
    .unwrap();
    match cli.command {
        Some(Commands::Create {
            volume,
            driver,
            capacity,
            app,
            ..
        }) => {
            assert_eq!(volume.as_deref(), Some("media"));
            assert_eq!(driver, None);
            assert_eq!(capacity, Some(1 << 30));
            assert_eq!(app, None);
        }
        _ => panic!("expected volume create"),
    }
    assert!(Cli::try_parse_from(["flmctl", "create", "--app", "demo"]).is_ok());
}

#[test]
fn create_rejects_mixed_resource_flags_and_invalid_capacity() {
    for args in [
        vec!["create"],
        vec!["create", "--volume", "media", "--app", "demo"],
        vec!["create", "--app", "demo", "--driver", "nfs"],
        vec!["create", "--volume", "media", "--resreq", "cpu=1"],
        vec!["create", "--volume", "media", "--recoverable", "false"],
        vec!["create", "--volume", "media", "--priority", "1"],
        vec!["create", "--volume", "../bad"],
        vec!["create", "--volume", "media", "--capacity", "0"],
        vec![
            "create",
            "--volume",
            "media",
            "--capacity",
            "9223372036854775808",
        ],
        vec!["create", "--volume", "media", "--capacity", "invalid"],
    ] {
        assert!(
            Cli::try_parse_from(std::iter::once("flmctl").chain(args.clone())).is_err(),
            "{args:?}"
        );
    }
}

#[test]
fn volume_deletion_requires_names_and_excludes_other_selections() {
    let cli = Cli::try_parse_from(["flmctl", "delete", "--volume", "one,two"]).unwrap();
    assert!(
        matches!(cli.command, Some(Commands::Delete { volume: Some(names), .. }) if names == ["one", "two"])
    );
    for args in [
        vec!["delete", "--volume"],
        vec!["delete", "--volume", "media", "--session"],
        vec!["delete", "--volume", "media", "--node"],
        vec!["delete", "--volume", "media", "--limit", "1"],
    ] {
        assert!(Cli::try_parse_from(std::iter::once("flmctl").chain(args)).is_err());
    }
}

#[test]
fn view_volume_accepts_long_and_short_flags_and_json() {
    for flag in ["-v", "--volume"] {
        let cli = Cli::try_parse_from(["flmctl", "view", flag, "media", "-o", "json"]).unwrap();
        assert!(
            matches!(cli.command, Some(Commands::View { volume: Some(name), output_format: Some(output), .. }) if name == "media" && output == "json")
        );
    }
    assert!(Cli::try_parse_from(["flmctl", "view", "--volume"]).is_err());
    for flag in ["--application", "--session", "--task", "--node"] {
        assert!(
            Cli::try_parse_from(["flmctl", "view", "--volume", "media", flag, "other"]).is_err()
        );
    }
}

#[test]
fn volume_creation_leaves_driver_selection_to_fsm_unless_explicit() {
    let attrs = crate::volume::attributes("media", None, Some(1 << 30));
    assert!(attrs.driver.is_empty());
    assert_eq!(attrs.capacity_bytes, Some(1 << 30));
    assert!(attrs.parameters.is_empty());
    let attrs = crate::volume::attributes("media", Some("custom-csi"), None);
    assert_eq!(attrs.driver, "custom-csi");
}
