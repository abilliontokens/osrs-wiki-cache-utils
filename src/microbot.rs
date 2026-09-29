use std::collections::HashSet;

use anyhow::{Result, bail};

use crate::code::{Checkout, CodeDocument, code_document, git, git_java_files, validate_checkout};

pub(crate) const MICROBOT_ORIGIN: &str = "https://github.com/chsami/Microbot";
pub(crate) const MICROBOT_HUB_ORIGIN: &str = "https://github.com/chsami/Microbot-Hub";

const CLIENT_LABEL: &str = "Microbot client";
const CLIENT_TEST_LABEL: &str = "Microbot client test";
const HUB_LABEL: &str = "Microbot Hub";
const HUB_TEST_LABEL: &str = "Microbot Hub test";
const CLIENT_MAIN_ROOT: &str = "runelite-client/src/main/java/net/runelite/client/plugins/microbot";
const CLIENT_TEST_ROOT: &str = "runelite-client/src/test/java/net/runelite/client/plugins/microbot";
const HUB_MAIN_ROOT: &str = "src/main/java";
const HUB_TEST_ROOT: &str = "src/test/java";
const HUB_PLUGIN_ROOT: &str = "src/main/java/net/runelite/client/plugins/microbot";
const CLIENT_KIND: &str = "microbot-client";
const CLIENT_TEST_KIND: &str = "microbot-client-test";
const HUB_KIND: &str = "microbothub";
const HUB_TEST_KIND: &str = "microbothub-test";

/// Microbot client and Microbot Hub documents with the commits they were read at.
#[derive(Debug)]
pub(crate) struct MicrobotSources {
    pub client_commit: String,
    pub client_committed_at: String,
    pub hub_commit: String,
    pub hub_committed_at: String,
    pub plugins: usize,
    pub documents: Vec<CodeDocument>,
}

/// Whether a code-index kind belongs to the Microbot client or Microbot Hub.
pub(crate) fn is_microbot_kind(kind: &str) -> bool {
    kind.starts_with(CLIENT_KIND) || kind.starts_with(HUB_KIND)
}

pub(crate) fn read_microbot_sources(
    client: Checkout<'_>,
    hub: Checkout<'_>,
) -> Result<MicrobotSources> {
    let client_commit = validate_checkout(client.root, client.commit, CLIENT_LABEL)?;
    let client_committed_at = git(client.root, &["show", "-s", "--format=%cI", &client_commit])?;
    let hub_commit = validate_checkout(hub.root, hub.commit, HUB_LABEL)?;
    let hub_committed_at = git(hub.root, &["show", "-s", "--format=%cI", &hub_commit])?;

    let client_files = git_java_files(
        client.root,
        &client_commit,
        &[CLIENT_MAIN_ROOT, CLIENT_TEST_ROOT],
        CLIENT_LABEL,
    )?;
    if client_files.is_empty() {
        bail!(
            "{CLIENT_LABEL} checkout contains no Java sources under {CLIENT_MAIN_ROOT} or {CLIENT_TEST_ROOT}"
        );
    }
    let mut documents = Vec::new();
    for (path, content) in client_files {
        documents.push(code_document(
            client_kind(&path),
            &path,
            &path,
            client_title(&path),
            content,
            &client_commit,
            &client_committed_at,
            MICROBOT_ORIGIN,
        ));
    }

    let hub_files = git_java_files(
        hub.root,
        &hub_commit,
        &[HUB_MAIN_ROOT, HUB_TEST_ROOT],
        HUB_LABEL,
    )?;
    if hub_files.is_empty() {
        bail!(
            "{HUB_LABEL} checkout contains no Java sources under {HUB_MAIN_ROOT} or {HUB_TEST_ROOT}"
        );
    }
    let plugins = count_plugin_packages(hub_files.iter().map(|(path, _)| path.as_str()));
    for (path, content) in hub_files {
        documents.push(code_document(
            &hub_kind(&path),
            &path,
            &path,
            &hub_title(&path),
            content,
            &hub_commit,
            &hub_committed_at,
            MICROBOT_HUB_ORIGIN,
        ));
    }

    Ok(MicrobotSources {
        client_commit,
        client_committed_at,
        hub_commit,
        hub_committed_at,
        plugins,
        documents,
    })
}

fn client_kind(path: &str) -> &'static str {
    if path.starts_with(CLIENT_TEST_ROOT) {
        CLIENT_TEST_KIND
    } else {
        CLIENT_KIND
    }
}

fn client_title(path: &str) -> &'static str {
    if path.starts_with(CLIENT_TEST_ROOT) {
        CLIENT_TEST_LABEL
    } else {
        CLIENT_LABEL
    }
}

fn hub_plugin(path: &str) -> Option<&str> {
    let remainder = path.strip_prefix(HUB_PLUGIN_ROOT)?.strip_prefix('/')?;
    let (plugin, rest) = remainder.split_once('/')?;
    if plugin.is_empty() || rest.is_empty() {
        return None;
    }
    Some(plugin)
}

fn is_hub_test(path: &str) -> bool {
    path.starts_with(HUB_TEST_ROOT)
}

fn hub_kind(path: &str) -> String {
    if is_hub_test(path) {
        return HUB_TEST_KIND.to_string();
    }
    match hub_plugin(path) {
        Some(plugin) => format!("{HUB_KIND}/{plugin}"),
        None => HUB_KIND.to_string(),
    }
}

fn hub_title(path: &str) -> String {
    if is_hub_test(path) {
        return HUB_TEST_LABEL.to_string();
    }
    match hub_plugin(path) {
        Some(plugin) => format!("{HUB_LABEL} {plugin}"),
        None => HUB_LABEL.to_string(),
    }
}

fn count_plugin_packages<'a>(paths: impl Iterator<Item = &'a str>) -> usize {
    paths.filter_map(hub_plugin).collect::<HashSet<_>>().len()
}

#[cfg(test)]
mod tests {
    use super::*;

    const HUB_PLUGIN_FILE: &str =
        "src/main/java/net/runelite/client/plugins/microbot/aiofighter/AIOFighterPlugin.java";
    const HUB_LOOSE_FILE: &str =
        "src/main/java/net/runelite/client/plugins/microbot/PluginConstants.java";
    const HUB_TEST_FILE: &str =
        "src/test/java/net/runelite/client/plugins/microbot/aiofighter/AIOFighterTest.java";
    const CLIENT_MAIN_FILE: &str =
        "runelite-client/src/main/java/net/runelite/client/plugins/microbot/Microbot.java";
    const CLIENT_TEST_FILE: &str =
        "runelite-client/src/test/java/net/runelite/client/plugins/microbot/MicrobotTest.java";

    #[test]
    fn derives_hub_kinds_from_paths() {
        assert_eq!(hub_kind(HUB_PLUGIN_FILE), "microbothub/aiofighter");
        assert_eq!(hub_kind(HUB_LOOSE_FILE), "microbothub");
        assert_eq!(
            hub_kind("src/main/java/net/runelite/client/plugins/microbot/Rs2Leprechaun.java"),
            "microbothub"
        );
    }

    #[test]
    fn separates_hub_test_sources_from_shared_main_sources() {
        assert_eq!(hub_kind(HUB_TEST_FILE), "microbothub-test");
        assert_eq!(
            hub_kind("src/test/java/net/runelite/client/plugins/microbot/PluginConstantsTest.java"),
            "microbothub-test"
        );
        assert_eq!(
            hub_kind("src/test/java/net/runelite/client/ScriptLifecycleTest.java"),
            "microbothub-test"
        );
        assert_eq!(
            hub_title("src/test/java/net/runelite/client/ScriptLifecycleTest.java"),
            "Microbot Hub test"
        );
        assert_ne!(hub_kind(HUB_TEST_FILE), hub_kind(HUB_LOOSE_FILE));
    }

    #[test]
    fn titles_hub_documents_by_plugin_package() {
        assert_eq!(hub_title(HUB_PLUGIN_FILE), "Microbot Hub aiofighter");
        assert_eq!(
            hub_title("src/main/java/net/runelite/client/plugins/microbot/Rs2Leprechaun.java"),
            "Microbot Hub"
        );
        assert_eq!(hub_title(HUB_TEST_FILE), "Microbot Hub test");
    }

    #[test]
    fn separates_client_main_and_test_kinds() {
        assert_eq!(client_kind(CLIENT_MAIN_FILE), "microbot-client");
        assert_eq!(client_kind(CLIENT_TEST_FILE), "microbot-client-test");
    }

    #[test]
    fn titles_client_documents_without_kind_tokens() {
        assert_eq!(client_title(CLIENT_MAIN_FILE), "Microbot client");
        assert_eq!(client_title(CLIENT_TEST_FILE), "Microbot client test");
    }

    #[test]
    fn keeps_kind_tokens_out_of_titles() {
        let titles = [
            client_title(CLIENT_MAIN_FILE).to_string(),
            client_title(CLIENT_TEST_FILE).to_string(),
            hub_title(HUB_PLUGIN_FILE),
            hub_title(HUB_LOOSE_FILE),
            hub_title(HUB_TEST_FILE),
        ];
        let kinds = [
            CLIENT_KIND,
            CLIENT_TEST_KIND,
            HUB_KIND,
            HUB_TEST_KIND,
            "microbothub/aiofighter",
        ];
        for title in &titles {
            for kind in kinds {
                assert!(
                    !title.contains(kind),
                    "title {title:?} leaks kind token {kind:?}"
                );
            }
        }
    }

    #[test]
    fn counts_plugin_packages_distinctly() {
        let paths = [
            HUB_PLUGIN_FILE,
            "src/main/java/net/runelite/client/plugins/microbot/aiofighter/AIOFighterConfig.java",
            "src/main/java/net/runelite/client/plugins/microbot/woodcutting/WoodcuttingPlugin.java",
            HUB_LOOSE_FILE,
            HUB_TEST_FILE,
            "src/test/java/net/runelite/client/plugins/microbot/woodcutting/WoodcuttingTest.java",
        ];
        assert_eq!(count_plugin_packages(paths.into_iter()), 2);
    }
}
