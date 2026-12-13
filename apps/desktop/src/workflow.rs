use std::path::{Path, PathBuf};
use std::sync::Arc;

use super::files::{FileVersion, ScenarioFile, check_destination, output_path};
use super::{output::StagedOutput, results, scenario};

pub(super) struct OpenedScenario {
    pub source: Arc<ScenarioFile>,
    pub rail: scenario::RailScenario,
}

impl OpenedScenario {
    /// Validates the file once and retains the tick-zero inputs for repeatable runs.
    pub fn open(path: &Path) -> Result<Self, String> {
        let (source, rail) = ScenarioFile::open(path)?;
        Ok(Self {
            source: Arc::new(source),
            rail,
        })
    }

    /// Returns a saveable recording only after execution, analysis and size validation succeed.
    pub fn run(&self) -> Result<Recording, String> {
        let mut rail = self.rail.clone();
        let (data, json) = results::record(
            rail.world,
            &mut rail.vehicle,
            &mut rail.clock,
            &mut rail.passengers,
            rail.max_ticks,
        )
        .map_err(|detail| format!("{}: {detail}", self.source.path.display()))?;

        Ok(Recording {
            data,
            source: self.source.clone(),
            json,
        })
    }
}

pub(super) struct Recording {
    pub data: results::RailResult,
    pub source: Arc<ScenarioFile>,
    json: String,
}

pub(super) struct SaveDestination {
    chosen: PathBuf,
    resolved: PathBuf,
    existing: Option<FileVersion>,
}

impl SaveDestination {
    pub fn replaces_existing(&self) -> bool {
        self.existing.is_some()
    }

    fn check_unchanged(&self) -> Result<(), String> {
        let unchanged = match &self.existing {
            Some(existing) => existing.matches(&self.resolved)?,
            None => !self
                .resolved
                .try_exists()
                .map_err(|error| format!("{}: {error}", self.chosen.display()))?,
        };
        if !unchanged {
            return Err(format!(
                "{}: output changed since selection; choose the destination again",
                self.chosen.display()
            ));
        }
        Ok(())
    }
}

impl Recording {
    /// Captures the destination before asking for consent to replace an existing file.
    pub fn prepare_save(
        &self,
        path: &Path,
        selected: &ScenarioFile,
    ) -> Result<SaveDestination, String> {
        let resolved = output_path(path, &[self.source.as_ref(), selected])?;
        let existing = FileVersion::capture(&resolved)?;
        Ok(SaveDestination {
            chosen: path.to_owned(),
            resolved,
            existing,
        })
    }

    /// Replaces the destination with the validated run after staging its complete contents.
    /// Both inputs keep their chosen names and file identities protected across edits and renames.
    /// Consent applies to the observed file identity, size, and modification time.
    /// A new destination created during Save is left intact.
    pub fn save(
        &self,
        mut destination: SaveDestination,
        selected: &ScenarioFile,
    ) -> Result<(), String> {
        let inputs = [self.source.as_ref(), selected];
        if output_path(&destination.chosen, &inputs)? != destination.resolved {
            return Err(format!(
                "{}: output target changed during saving",
                destination.chosen.display()
            ));
        }
        destination.check_unchanged()?;

        let resolved = destination.resolved.clone();
        let overwrite = destination.replaces_existing();
        StagedOutput::new(&resolved, &self.json, None)?.replace(&resolved, overwrite, |staged| {
            check_destination(staged, &destination.chosen, &resolved, &inputs)?;
            // shortcut: external writers can race the final check; coordinate them if concurrent replacement becomes supported.
            destination.check_unchanged()?;
            // FAT cannot replace a destination while its identity handle is still open.
            drop(destination.existing.take());
            Ok(())
        })
    }
}
