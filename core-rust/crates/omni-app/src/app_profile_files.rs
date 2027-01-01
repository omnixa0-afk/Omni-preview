// Files of the open profile, copied without the app. A file of gigabytes taken in, saved out or packed
// into a backup used to hold the app's one lock for the whole copy: a call did not ring and «Завершить»
// did nothing until it ended (docs/bugs/a-large-copy-stopped-the-core.md). The app is asked only for what
// the copy needs — a connection of its own and the profile it is for — and the copy runs after it.
//
// NB: `include!`d into lib.rs.

/// The files of one profile, to be worked on without the app. The profile may be left meanwhile: what
/// was made for it is then refused and removed ([`ProfileFiles::ensure_still_open`]).
pub struct ProfileFiles {
    storage: Storage,
    profile: LocalProfileId,
}

/// A backup about to be written ([`OmniApp::current_backup`]).
pub struct ProfileBackup {
    files: ProfileFiles,
    destination: PathBuf,
    /// The database with its files, or the database alone.
    with_files: bool,
}

/// A download that was asked for ([`OmniApp::begin_attachment_download`]).
pub enum AttachmentDownload {
    /// Asked of the peer: the message as it is now.
    Asked(Box<ChatMessageRecord>),
    /// The file is already here: only a copy is to be made.
    Copy(AttachmentCopy),
}

pub struct AttachmentCopy {
    files: ProfileFiles,
    message_id: String,
    save_path: PathBuf,
}

/// A message's file about to be written out ([`OmniApp::document_export`]).
#[cfg(target_os = "android")]
pub struct DocumentExport {
    input: omni_crypto::FileAtRestReader,
    size: u64,
}

impl OmniApp {
    pub fn profile_files(&self, operation: &str) -> OmniResult<ProfileFiles> {
        let _ = self.ensure_runtime_profile_active(operation)?;
        let profile = self
            .storage
            .get_active_profile_id()?
            .ok_or_else(|| OmniError::InvalidInput("open a profile first".to_string()))?;
        Ok(ProfileFiles { storage: Storage::open(self.storage.db_path())?, profile })
    }

    /// A backup of the open profile at `destination`: with its files, or the database alone.
    pub fn current_backup(&self, destination: impl AsRef<Path>, with_files: bool) -> OmniResult<ProfileBackup> {
        let files = self.profile_files("export_current_database_backup")?;
        self.refuse_while_controlled_with_limited_access("saving a backup")?;
        Ok(ProfileBackup { files, destination: destination.as_ref().to_path_buf(), with_files })
    }

    /// Save a message's file to `save_path`: asked of the peer now, or a copy of the one that is here,
    /// which [`AttachmentDownload::finish`] makes.
    pub fn begin_attachment_download(
        &self,
        message_id: impl AsRef<str>,
        save_path: impl AsRef<str>,
    ) -> OmniResult<AttachmentDownload> {
        let files = self.profile_files("request_attachment_download")?;
        let (message_id, save_path) = (message_id.as_ref().trim(), save_path.as_ref().trim());
        if self.check_attachment_download(message_id, Some(save_path))?.attachment.local_blob_available {
            return Ok(AttachmentDownload::Copy(AttachmentCopy {
                files,
                message_id: message_id.to_string(),
                save_path: PathBuf::from(save_path),
            }));
        }
        Ok(AttachmentDownload::Asked(Box::new(self.start_attachment_download(message_id, Some(save_path))?)))
    }

    /// A message's file, opened to be written out.
    #[cfg(target_os = "android")]
    pub fn document_export(&self, id: &str) -> OmniResult<DocumentExport> {
        let _ = self.ensure_runtime_profile_active("export_document")?;
        let attachment = self.storage.get_message(id)?.attachment
            .ok_or_else(|| OmniError::InvalidInput("missing attachment".into()))?;
        let path = attachment.local_copy_path.map(PathBuf::from)
            .filter(|path| self.storage.is_internal_media_path(path))
            .ok_or_else(|| OmniError::InvalidInput("no internal copy".into()))?;
        let input = self.storage.open_media_file(&path)?;
        let size = attachment.file_size_bytes as u64;
        if input.len() != size {
            return Err(OmniError::Storage("incomplete attachment".into()));
        }
        Ok(DocumentExport { input, size })
    }
}

#[cfg(target_os = "android")]
impl DocumentExport {
    pub fn write_to(mut self, mut output: impl std::io::Write) -> OmniResult<()> {
        let written = std::io::copy(&mut self.input, &mut output)
            .map_err(|_| OmniError::Storage("document write failed".into()))?;
        if written != self.size {
            return Err(OmniError::Storage("incomplete export".into()));
        }
        Ok(())
    }
}

impl AttachmentDownload {
    pub fn finish(self) -> OmniResult<ChatMessageRecord> {
        match self {
            Self::Asked(message) => Ok(*message),
            Self::Copy(AttachmentCopy { files, message_id, save_path }) => {
                files.storage.save_attachment_copy_to_path(&message_id, &save_path, current_unix_ms())?;
                files.storage.get_message(&message_id)
            }
        }
    }
}

impl ProfileBackup {
    pub fn write(&self) -> OmniResult<()> {
        let (files, destination) = (&self.files, self.destination.as_path());
        if !self.with_files {
            return export_plain_profile_copy(files, destination).map(|_| ());
        }
        ensure_distinct_paths(
            files.storage.db_path(),
            destination,
            "backup destination must not match the current database",
        )?;
        // `.omnibackup` — the encrypted file (Г); any other name — the plain copy the dev tools use.
        if destination.extension().is_some_and(|extension| extension.eq_ignore_ascii_case("omnibackup")) {
            return write_encrypted_backup(files, destination);
        }
        ensure_backup_bundle_destination_is_free(destination)?;
        let own_files = export_plain_profile_copy(files, destination)?;
        export_backup_bundle_contents(files.storage.db_path(), destination, Some(&own_files))
    }
}

impl ProfileFiles {
    /// The profile these files are of is still the open one. Storage answers for whichever profile is
    /// open now, so what was read or made without the app counts only after this.
    pub(crate) fn ensure_still_open(&self) -> OmniResult<()> {
        // A signed-out profile stays the current one, locked.
        if self.storage.get_active_profile_id()?.as_ref() == Some(&self.profile)
            && self
                .storage
                .get_local_profile_summary(&self.profile)?
                .is_some_and(|profile| omni_identity::build_profile_lifecycle_summary(&profile).state == LocalProfileState::SignedIn)
        {
            return Ok(());
        }
        Err(OmniError::InvalidInput("the profile was closed meanwhile".to_string()))
    }

    /// `path` was made for the profile: it goes if the profile was left while it was being made.
    fn staged(&self, path: PathBuf) -> OmniResult<VoiceRecordingStaged> {
        if let Err(error) = self.ensure_still_open() {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        Ok(VoiceRecordingStaged { path: path.to_string_lossy().into_owned() })
    }

    /// A file with no path of its own (a phone gives a descriptor) into our store, to be sent from there:
    /// any size, read as a stream.
    pub fn stage_outgoing_file(&self, input: impl std::io::Read) -> OmniResult<VoiceRecordingStaged> {
        self.staged(self.storage.stage_outgoing_file(input)?.0)
    }

    /// A voice message the phone's own recorder wrote (Ogg/Opus), with the outline the shell drew.
    pub fn stage_voice_file(&self, input: impl std::io::Read, waveform_b64: &str) -> OmniResult<VoiceRecordingStaged> {
        use base64::Engine as _;
        let waveform = base64::engine::general_purpose::STANDARD
            .decode(waveform_b64)
            .map_err(|_| OmniError::InvalidInput("the outline is not base64".to_string()))?;
        let bytes = read_bounded(input, omni_storage::voice::VOICE_RECEIVED_MAX_BYTES)?;
        let packets = omni_storage::voice::read_voice_ogg(&bytes)?.packets;
        self.staged(self.storage.stage_voice_recording(&packets, &waveform)?)
    }

    /// A video message's recording (MP4) with its first frame's small JPEG.
    pub fn stage_video_note_file(&self, input: impl std::io::Read, preview_b64: &str) -> OmniResult<VoiceRecordingStaged> {
        use base64::Engine as _;
        let preview = base64::engine::general_purpose::STANDARD
            .decode(preview_b64)
            .map_err(|_| OmniError::InvalidInput("the preview is not base64".to_string()))?;
        let bytes = read_bounded(input, omni_storage::video_note::VIDEO_NOTE_RECEIVED_MAX_BYTES)?;
        self.staged(self.storage.stage_video_note_recording(&bytes, &preview)?)
    }

    /// A path an outside program can open the file at: a file the user saved is its own path; one in
    /// Omni's storage is copied out plain into `<data>\tmp\open\<random>\<file name>`.
    pub fn open_media_file_copy(
        &self,
        path: impl AsRef<str>,
        file_name: impl AsRef<str>,
    ) -> OmniResult<MediaFileOpenCopy> {
        let source = PathBuf::from(path.as_ref().trim());
        if !self.storage.is_internal_media_path(&source) {
            return Ok(MediaFileOpenCopy {
                path: source.to_string_lossy().into_owned(),
            });
        }
        let dir = media_open_copies_dir(self.storage.db_path())
            .ok_or_else(|| OmniError::Storage("invalid database path".to_string()))?
            .join(hex::encode(omni_crypto::random_bytes(6)?));
        fs::create_dir_all(&dir).map_err(|error| {
            OmniError::Storage(format!("failed to create '{}': {error}", dir.display()))
        })?;
        let name = Path::new(file_name.as_ref().trim())
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .filter(|name| !name.is_empty())
            .or_else(|| source.file_name().map(|name| name.to_string_lossy().into_owned()))
            .unwrap_or_else(|| "file".to_string());
        let mut destination = dir.join(&name);
        self.storage.copy_media_file(&source, &destination)?;
        // A picture opens as the picture it is, whatever the sender named it (V-18,
        // docs/decisions/received-file-safety.md): the extension of the copy follows its bytes.
        if let Some(extension) = image_extension_of(&destination) {
            let named = Path::new(&name)
                .extension()
                .map(|ext| ext.to_string_lossy().to_ascii_lowercase());
            if !named.as_deref().is_some_and(|ext| same_image_extension(ext, extension)) {
                let stem = Path::new(&name).file_stem().map(|stem| stem.to_string_lossy().into_owned());
                let renamed = dir.join(format!("{}.{extension}", stem.as_deref().unwrap_or("image")));
                fs::rename(&destination, &renamed).map_err(|error| {
                    OmniError::Storage(format!("failed to name '{}': {error}", renamed.display()))
                })?;
                destination = renamed;
            }
        }
        // Signing out clears the plain copies: one finished after that goes too.
        if let Err(error) = self.ensure_still_open() {
            let _ = fs::remove_dir_all(&dir);
            return Err(error);
        }
        Ok(MediaFileOpenCopy {
            path: destination.to_string_lossy().into_owned(),
        })
    }
}
