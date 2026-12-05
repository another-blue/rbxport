//! Headless overnight import + analysis for a dedicated rekordbox-shaped library.
//!
//! Audio stays under archive. The library (master.db + share/) lives under
//! projects. Guest and Mac both use `/Volumes/...` so `FolderPath` stays
//! portable:
//!
//! ```text
//! rbxport-batch init --library /Volumes/projects/rbxport
//! rbxport-batch import --library /Volumes/projects/rbxport --music /Volumes/archive/albums
//! rbxport-batch analyse --library /Volumes/projects/rbxport --limit 20
//! ```

#![allow(clippy::print_stdout, clippy::print_stderr)]

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use clap::{Parser, Subcommand};
use rbl_analysis::AnalysisPreset;
use rbl_db::import::{audio_files_in, WalkBudget};
use rbl_db::new_library::{create_at, open_at};
use rbl_db::write::{AnalysisWrite, Writer, ANALYSED_BY_THIS_APP};
use rbl_db::{Library, LibraryLocation, OpenMode};
use rusqlite::params;
use tracing::{info, warn};

/// Cap decode head the same way the desktop analysis queue does.
const DECODE_CAP_SECS: f64 = 1800.0;
const IMPORT_MAX_DEPTH: usize = 32;
const IMPORT_MAX_ENTRIES: usize = 500_000;

#[derive(Parser, Debug)]
#[command(name = "rbxport-batch", about = "Headless rekordbox-compatible analysis")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Create an empty library directory (`master.db` + `share/`).
    Init {
        #[arg(long)]
        library: PathBuf,
    },
    /// Import audio under `--music` that is not already in the library.
    Import {
        #[arg(long)]
        library: PathBuf,
        #[arg(long)]
        music: PathBuf,
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Analyse tracks that still need a grid (or force all with `--force`).
    Analyse {
        #[arg(long)]
        library: PathBuf,
        #[arg(long)]
        limit: Option<usize>,
        #[arg(long)]
        force: bool,
        #[arg(long, default_value = "rbxport")]
        preset: String,
    },
    /// Print library and pending counts.
    Status {
        #[arg(long)]
        library: PathBuf,
    },
}

fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::from_default_env().add_directive("info".parse().unwrap_or_default()))
        .with_writer(std::io::stderr)
        .init();
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            eprintln!("rbxport-batch: {err}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<(), String> {
    match cli.cmd {
        Cmd::Init { library } => {
            let location = create_at(&library).map_err(err)?;
            println!("created {}", location.master_db.display());
            Ok(())
        }
        Cmd::Import { library, music, limit } => import(&library, &music, limit),
        Cmd::Analyse { library, limit, force, preset } => analyse(&library, limit, force, &preset),
        Cmd::Status { library } => status(&library),
    }
}

fn location(library: &Path) -> Result<LibraryLocation, String> {
    open_at(library).map_err(err)
}

fn writer(location: LibraryLocation) -> Result<Writer, String> {
    let backup = location
        .master_db
        .parent()
        .map(|dir| dir.join("backups"))
        .ok_or_else(|| "library path has no parent".to_owned())?;
    let mut writer = Writer::open(location, backup).map_err(err)?;
    writer.disable_automatic_backups();
    writer.mark_backed_up();
    Ok(writer)
}

fn import(library: &Path, music: &Path, limit: Option<usize>) -> Result<(), String> {
    if !music.is_dir() {
        return Err(format!("{} is not a directory", music.display()));
    }
    let location = location(library)?;
    let mut budget = WalkBudget::new(IMPORT_MAX_DEPTH, IMPORT_MAX_ENTRIES);
    let mut files = audio_files_in(music, &mut budget);
    if let Some(limit) = limit {
        files.truncate(limit);
    }
    info!(count = files.len(), root = %music.display(), "import scan");
    let mut writer = writer(location)?;
    let mut added = 0usize;
    let mut skipped = 0usize;
    let mut failed = 0usize;
    for path in &files {
        match writer.track_id_at(path).map_err(err)? {
            Some(_) => skipped += 1,
            None => match writer.import_file(path) {
                Ok(id) => {
                    added += 1;
                    println!("import  {id}  {}", path.display());
                }
                Err(error) => {
                    failed += 1;
                    warn!(%error, path = %path.display(), "import failed");
                    println!("fail    {}", path.display());
                }
            },
        }
    }
    println!("import done: {added} added, {skipped} already present, {failed} failed");
    Ok(())
}

fn analyse(library: &Path, limit: Option<usize>, force: bool, preset_name: &str) -> Result<(), String> {
    let preset = match preset_name {
        "rekordbox" => AnalysisPreset::Rekordbox,
        "rbxport" => AnalysisPreset::Rbxport,
        other => return Err(format!("unknown preset {other:?}; use rbxport or rekordbox")),
    };
    let options = preset.options();
    let location = location(library)?;
    let share = location.share_root.clone();
    let tracks = pending_tracks(&location, force, limit)?;
    info!(count = tracks.len(), force, "analyse queue");
    let mut ok = 0usize;
    let mut failed = 0usize;
    for track in tracks {
        let started = Instant::now();
        match analyse_one(&location, &share, &track, &options) {
            Ok(result) => {
                ok += 1;
                println!(
                    "analyse {}  bpm={:.2}  key={}  beats={}  {:.1}s  {}",
                    track.id,
                    f64::from(result.bpm_x100) / 100.0,
                    result.key.as_deref().unwrap_or("-"),
                    result.beats,
                    started.elapsed().as_secs_f64(),
                    track.path.display()
                );
            }
            Err(error) => {
                failed += 1;
                warn!(%error, id = %track.id, path = %track.path.display(), "analyse failed");
                println!("fail    {}  {}", track.id, track.path.display());
            }
        }
    }
    println!("analyse done: {ok} ok, {failed} failed");
    Ok(())
}

struct TrackRow {
    id: String,
    path: PathBuf,
    analysis_path: String,
}

struct AnalyseOk {
    bpm_x100: u32,
    key: Option<String>,
    beats: usize,
}

fn pending_tracks(location: &LibraryLocation, force: bool, limit: Option<usize>) -> Result<Vec<TrackRow>, String> {
    let library = Library::open(location.clone(), OpenMode::ReadOnly).map_err(err)?;
    let sql = if force {
        "SELECT ID, FolderPath, COALESCE(AnalysisDataPath, '')
         FROM djmdContent
         WHERE rb_local_deleted = 0 AND FolderPath IS NOT NULL AND FolderPath != ''
         ORDER BY ID"
    } else {
        "SELECT ID, FolderPath, COALESCE(AnalysisDataPath, '')
         FROM djmdContent
         WHERE rb_local_deleted = 0
           AND FolderPath IS NOT NULL AND FolderPath != ''
           AND (Analysed IS NULL OR Analysed = 0 OR AnalysisDataPath IS NULL OR AnalysisDataPath = '')
         ORDER BY ID"
    };
    let mut stmt = library.connection().prepare(sql).map_err(err)?;
    let rows = stmt
        .query_map([], |row| {
            Ok(TrackRow {
                id: row.get(0)?,
                path: PathBuf::from(row.get::<_, String>(1)?),
                analysis_path: row.get(2)?,
            })
        })
        .map_err(err)?;
    let mut tracks = Vec::new();
    for row in rows {
        tracks.push(row.map_err(err)?);
        if limit.is_some_and(|n| tracks.len() >= n) {
            break;
        }
    }
    Ok(tracks)
}

fn analyse_one(
    location: &LibraryLocation,
    share: &Path,
    track: &TrackRow,
    options: &rbl_analysis::AnalysisOptions,
) -> Result<AnalyseOk, String> {
    if !track.path.is_file() {
        return Err(format!("missing audio {}", track.path.display()));
    }
    let (analysis, duration_secs) = analyse_file(&track.path, options, DECODE_CAP_SECS)?;
    let mut writer = writer(location.clone())?;
    writer.import_artwork(&track.id).map_err(err)?;
    let relative = if track.analysis_path.is_empty() {
        writer.analysis_data_path_for(&track.id).map_err(err)?
    } else {
        track.analysis_path.clone()
    };
    let dat = rbl_anlz::resolve(share, &relative);
    let existing = [
        rbl_anlz::Anlz::read(&dat).ok(),
        rbl_anlz::Anlz::read(&rbl_anlz::sibling(&dat, "EXT")).ok(),
        rbl_anlz::Anlz::read(&rbl_anlz::sibling(&dat, "2EX")).ok(),
    ];
    let beats: Vec<rbl_anlz::Beat> = analysis
        .tempo
        .beats
        .iter()
        .map(|b| rbl_anlz::Beat {
            beat_number: b.beat_number,
            tempo_x100: b.tempo_x100,
            time_ms: b.time_ms,
        })
        .collect();
    let columns: Vec<rbl_anlz::BandColumn> = analysis
        .waveform
        .columns
        .iter()
        .map(|c| rbl_anlz::BandColumn {
            low: c.low,
            mid: c.mid,
            high: c.high,
            peak: c.peak,
        })
        .collect();
    let files = rbl_anlz::author_with_overview(
        &rbl_anlz::share_tree_ppth(&track.path.to_string_lossy()),
        &beats,
        &columns,
        analysis.waveform.overview.as_slice().try_into().ok(),
        rbl_anlz::Existing {
            dat: existing[0].as_ref(),
            ext: existing[1].as_ref(),
            two_ex: existing[2].as_ref(),
        },
    );
    write_analysis_files(&dat, &files).map_err(|e| e.to_string())?;
    let bpm_x100 = (analysis.tempo.bpm * 100.0).round().clamp(0.0, f64::from(u32::MAX)) as u32;
    let key = analysis.key.as_ref().map(|k| k.name.clone());
    if let Some(name) = key.as_deref() {
        writer.ensure_detected_key(name).map_err(err)?;
    }
    let length_sec = Some(duration_secs.round().clamp(0.0, f64::from(u32::MAX)) as u32);
    writer
        .set_analysis(
            &track.id,
            &AnalysisWrite {
                bpm_x100,
                key: key.as_deref(),
                analysis_path: &relative,
                length_sec,
            },
        )
        .map_err(err)?;
    Ok(AnalyseOk {
        bpm_x100,
        key,
        beats: beats.len(),
    })
}

fn analyse_file(
    path: &Path,
    options: &rbl_analysis::AnalysisOptions,
    head_secs: f64,
) -> Result<(rbl_analysis::Analysis, f64), String> {
    let mut stream = rbl_audio::MonoStream::open(path).map_err(|e| e.to_string())?;
    let cap = (head_secs.max(0.0) * f64::from(stream.sample_rate())) as usize;
    let mut head: Vec<f32> = Vec::with_capacity(cap.min(1 << 24));
    let mut builder: Option<rbl_analysis::waveform::Builder> = None;
    let mut fed = 0usize;
    let mut past_head = false;
    while let Some(chunk) = stream.next_chunk() {
        if past_head {
            if let Some(builder) = builder.as_mut() {
                builder.push(chunk);
            }
        } else {
            head.extend_from_slice(chunk);
            if head.len() > cap {
                let builder = builder.get_or_insert_with(|| rbl_analysis::waveform::Builder::new(stream.sample_rate()));
                builder.push(&head[fed..]);
                fed = head.len();
                head.truncate(cap);
                head.shrink_to_fit();
                past_head = true;
            }
        }
    }
    if head.is_empty() {
        return Err("decoded no samples".into());
    }
    let rate = stream.sample_rate();
    let mut analysis = rbl_analysis::analyse_with(&head, rate, *options);
    let Some(builder) = builder.filter(|_| past_head) else {
        #[allow(clippy::cast_precision_loss)]
        let duration = head.len() as f64 / f64::from(rate.max(1));
        return Ok((analysis, duration));
    };
    #[allow(clippy::cast_precision_loss)]
    let duration_secs = builder.samples() as f64 / f64::from(rate.max(1));
    analysis.peak = analysis.peak.max(builder.peak());
    analysis.tempo.extend_to(duration_secs);
    analysis.waveform = builder.finish();
    Ok((analysis, duration_secs))
}

fn write_analysis_files(dat: &Path, files: &rbl_anlz::AnalysisFiles) -> std::io::Result<()> {
    if let Some(dir) = dat.parent() {
        std::fs::create_dir_all(dir)?;
    }
    for (path, bytes) in [
        (dat.to_path_buf(), &files.dat),
        (rbl_anlz::sibling(dat, "EXT"), &files.ext),
        (rbl_anlz::sibling(dat, "2EX"), &files.two_ex),
    ] {
        rbl_core::durable::write(&path, bytes)?;
    }
    Ok(())
}

fn status(library: &Path) -> Result<(), String> {
    let location = location(library)?;
    let db = Library::open(location, OpenMode::ReadOnly).map_err(err)?;
    let total: i64 = db
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM djmdContent WHERE rb_local_deleted = 0",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    let analysed: i64 = db
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM djmdContent
             WHERE rb_local_deleted = 0 AND Analysed = ?1 AND AnalysisDataPath IS NOT NULL AND AnalysisDataPath != ''",
            params![ANALYSED_BY_THIS_APP],
            |r| r.get(0),
        )
        .map_err(err)?;
    let pending: i64 = db
        .connection()
        .query_row(
            "SELECT COUNT(*) FROM djmdContent
             WHERE rb_local_deleted = 0
               AND FolderPath IS NOT NULL AND FolderPath != ''
               AND (Analysed IS NULL OR Analysed = 0 OR AnalysisDataPath IS NULL OR AnalysisDataPath = '')",
            [],
            |r| r.get(0),
        )
        .map_err(err)?;
    println!("library  {}", library.display());
    println!("tracks   {total}");
    println!("analysed {analysed}");
    println!("pending  {pending}");
    let _ = ANALYSED_BY_THIS_APP;
    Ok(())
}

fn err(error: impl std::fmt::Display) -> String {
    error.to_string()
}
