//! The phone/web renderer is the same React bundle the desktop window loads.
//! Release builds embed it in the executable (`frontendDist`), so the remote
//! web server reads it from Tauri's asset table instead of shipping a second
//! copy. In the browser the bundle picks the `/api/rpc` + `/live` transport.

use std::{collections::HashSet, path::PathBuf, sync::Arc};

use coterm_web::server::{EmbeddedRenderer, RendererAssets};
use tauri::{AppHandle, AssetResolver, Runtime};

struct TauriEmbeddedRenderer<R: Runtime> {
    resolver: AssetResolver<R>,
    /// Exact bundle file names. Tauri's own lookup falls back to index.html
    /// for unknown paths; the web server keeps Electron's 404 instead.
    keys: HashSet<String>,
}

impl<R: Runtime> EmbeddedRenderer for TauriEmbeddedRenderer<R> {
    fn asset(&self, relative_path: &str) -> Option<Vec<u8>> {
        if !self.keys.contains(relative_path) {
            return None;
        }
        self.resolver
            .get(relative_path.to_owned())
            .map(|asset| asset.bytes)
    }
}

fn embedded_keys<R: Runtime>(resolver: &AssetResolver<R>) -> HashSet<String> {
    resolver
        .iter()
        .map(|(key, _)| key.trim_start_matches('/').replace('\\', "/"))
        .filter(|key| !key.is_empty())
        .collect()
}

/// Renderer served by the remote web server. A dev build that points at the
/// Vite dev server embeds nothing, so it falls back to the built
/// `out/renderer` folder when one exists.
pub fn renderer_assets<R: Runtime>(app: &AppHandle<R>) -> RendererAssets {
    let resolver = app.asset_resolver();
    let keys = embedded_keys(&resolver);
    if keys.is_empty()
        && cfg!(debug_assertions)
        && let Some(directory) = built_renderer_directory()
    {
        return RendererAssets::Directory(directory);
    }
    if keys.is_empty() {
        tracing::warn!(
            target = "coterm::web",
            "No embedded web renderer; remote browsers will get 404 for the page"
        );
    }
    RendererAssets::Embedded(Arc::new(TauriEmbeddedRenderer { resolver, keys }))
}

fn built_renderer_directory() -> Option<PathBuf> {
    let directory = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../out/renderer");
    directory.join("index.html").is_file().then_some(directory)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::{borrow::Cow, collections::HashMap};

    use tauri::utils::assets::{AssetKey, AssetsIter, CspHash};

    use super::*;

    /// In-memory stand-in for the compiled `EmbeddedAssets` table.
    pub(crate) struct MemoryAssets(pub HashMap<String, Vec<u8>>);

    impl<R: Runtime> tauri::Assets<R> for MemoryAssets {
        fn get(&self, key: &AssetKey) -> Option<Cow<'_, [u8]>> {
            self.0
                .get(key.as_ref())
                .map(|bytes| Cow::Borrowed(&bytes[..]))
        }

        fn iter(&self) -> Box<AssetsIter<'_>> {
            Box::new(
                self.0
                    .iter()
                    .map(|(key, bytes)| (Cow::Borrowed(key.as_str()), Cow::Borrowed(&bytes[..]))),
            )
        }

        fn csp_hashes(&self, _html_path: &AssetKey) -> Box<dyn Iterator<Item = CspHash<'_>> + '_> {
            Box::new(std::iter::empty())
        }
    }

    /// A mock Tauri app whose asset table holds `files` (relative paths).
    pub(crate) fn app_with_assets(files: &[(&str, &[u8])]) -> tauri::App<tauri::test::MockRuntime> {
        let mut context = tauri::test::mock_context(tauri::test::noop_assets());
        context.set_assets(Box::new(MemoryAssets(
            files
                .iter()
                .map(|(path, bytes)| (format!("/{path}"), bytes.to_vec()))
                .collect(),
        )));
        tauri::test::mock_builder().build(context).unwrap()
    }

    #[test]
    fn embedded_renderer_reads_exact_bundle_files_only() {
        let app = app_with_assets(&[
            ("index.html", b"<!doctype html><div id=root></div>"),
            ("assets/app-ABCD1234.js", b"globalThis.coterm = true;"),
        ]);
        let RendererAssets::Embedded(renderer) = renderer_assets(app.handle()) else {
            panic!("a release-style asset table must be served from memory");
        };
        assert_eq!(
            renderer.asset("index.html").unwrap(),
            b"<!doctype html><div id=root></div>"
        );
        assert_eq!(
            renderer.asset("assets/app-ABCD1234.js").unwrap(),
            b"globalThis.coterm = true;"
        );
        // Tauri would answer index.html here; the web server needs a 404.
        assert!(renderer.asset("missing/route").is_none());
        assert!(renderer.asset("").is_none());
    }
}
