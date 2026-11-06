//! End-to-end smoke test: boot the full backend in a tempdir, ingest a
//! fixture audio file via the library API, and assert the row lands in the DB.
//!
//! Notes:
//! - Roots `Paths` in the tempdir through `Paths::rooted_at`, which derives every
//!   path from a root it is handed. What that leaves uncovered is `resolve`'s
//!   choice of root, and steering that means `NEKONETEASE_DATA_DIR` or
//!   `XDG_DATA_HOME`, a process-global mutation this binary would need `unsafe`
//!   for. `crates/nekonetease-core/src/tests/config_tests.rs` drives the choice
//!   under the env lock instead.
//! - `AppState::init` opens the default audio device; machines without
//!   audio will fail here. The `test` job points ALSA's default PCM at the
//!   userspace `null` device, so this runs headless there; `test-windows` skips
//!   it by name instead, WASAPI having no equivalent short of a signed virtual
//!   audio driver. Both jobs are in `.github/workflows/release.yml`.

use std::path::PathBuf;

use nekonetease_app::library;
use nekonetease_app::library::scan::{OnStop, ScanOutcome};
use nekonetease_app::state::AppState;
use nekonetease_core::config::Paths;
use nekonetease_core::error::AppError;

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn headless_scan_persists_track() -> Result<(), AppError> {
    let tmp = tempfile::tempdir()?;

    let paths = Paths::rooted_at(tmp.path().to_path_buf());
    paths.create_dirs()?;
    let runtime = tokio::runtime::Handle::current();
    let (state, _channels) = AppState::init(paths, runtime).await?;

    // Its own directory rather than the shared corpus, and that is the assertion below:
    // this scans a folder and counts what lands, so the fixture set has to be exactly one.
    let fixtures =
        PathBuf::from(env!("NEKONETEASE_REPO_ROOT")).join("crates/nekonetease/tests/fixtures");
    assert!(fixtures.join("silence-1s.flac").exists(), "fixture missing — regenerate with ffmpeg");

    let music = tmp.path().join("music");
    std::fs::create_dir(&music)?;
    let file = music.join("silence-1s.flac");
    std::fs::copy(fixtures.join("silence-1s.flac"), &file)?;
    let folder =
        library::settings::add_folder(&state, music.to_string_lossy().into_owned()).await?;

    let outcome = library::scan::scan_folder(&state, folder.id, OnStop::Keep).await?;
    assert_eq!(
        outcome,
        ScanOutcome::Completed { inserted: 1 },
        "expected exactly the silence fixture to ingest"
    );

    let tracks = library::tracks::get_tracks(&state.db).await?;
    assert_eq!(tracks.len(), 1, "exactly one track should be in DB");

    let row = &tracks[0];
    assert_eq!(row.title, "Silence Fixture");
    assert_eq!(row.artist.as_deref(), Some("Test Artist"));
    assert_eq!(row.album.as_deref(), Some("Test Album"));

    let changed = state.library_changed.subscribe();
    std::fs::remove_file(file)?;
    let emptied = library::scan::scan_folder(&state, folder.id, OnStop::Keep).await?;
    assert_eq!(emptied, ScanOutcome::Completed { inserted: 0 });
    assert_eq!(
        library::tracks::get_tracks(&state.db).await?,
        Vec::<nekonetease_core::entities::track::TrackListRow>::new()
    );
    assert!(changed.has_changed().unwrap_or(false), "an emptied library refreshes its views");
    Ok(())
}
