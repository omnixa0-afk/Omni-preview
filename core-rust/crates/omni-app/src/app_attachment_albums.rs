//! Several files sent at once (docs/decisions/multi-file-messages.md): each file is a message of its
//! own, the files of one album carry the same `AttachmentAlbumV1` and the chat draws them as one.
//! Photos and files go as separate albums; each album has at most `ATTACHMENT_ALBUM_MAX_FILES`.

use omni_types::{AttachmentAlbumV1, OmniError, OmniResult, SendAttachmentsOutcome, SendAttachmentsStop, ATTACHMENT_ALBUM_MAX_FILES};

/// The most files one call sends; past it the person sends again. Bounds the work one call does
/// (each file is read and hashed) — ten full albums.
pub(crate) const SEND_FILES_MAX: usize = 10 * ATTACHMENT_ALBUM_MAX_FILES;

/// How `files` (each a photo or not, in the order picked) go out: the indexes of each album's files,
/// in sending order. Photos and files apart, each kind in the order it first appears, each cut into
/// albums of at most 12. An album of one is a file sent alone.
pub(crate) fn plan_albums(as_photo: &[bool]) -> Vec<Vec<usize>> {
    let mut kinds: Vec<(bool, Vec<usize>)> = Vec::new();
    for (index, photo) in as_photo.iter().copied().enumerate() {
        match kinds.iter_mut().find(|(kind, _)| *kind == photo) {
            Some((_, files)) => files.push(index),
            None => kinds.push((photo, vec![index])),
        }
    }
    kinds
        .into_iter()
        .flat_map(|(_, files)| {
            files
                .chunks(ATTACHMENT_ALBUM_MAX_FILES)
                .map(<[usize]>::to_vec)
                .collect::<Vec<_>>()
        })
        .collect()
}

/// The album marks for one planned album: none for a file alone.
pub(crate) fn album_marks(len: usize) -> Vec<Option<AttachmentAlbumV1>> {
    if len < 2 {
        return vec![None; len];
    }
    let key = omni_crypto::generate_group_key();
    let id = hex::encode(&key[..16]);
    // `plan_albums` never makes one longer than 12, so the count fits.
    let count = u8::try_from(len).unwrap_or(u8::MAX);
    (0..count)
        .map(|index| Some(AttachmentAlbumV1 { id: id.clone(), index, count }))
        .collect()
}

/// A send of several files is refused whole, before anything goes, when it is empty, too big, or
/// names a file that is not there — not after half of it has left.
pub(crate) fn check_files_to_send(paths: &[&str]) -> OmniResult<()> {
    if paths.is_empty() {
        return Err(OmniError::InvalidInput("no files to send".into()));
    }
    if paths.len() > SEND_FILES_MAX {
        return Err(OmniError::InvalidInput(format!("at most {SEND_FILES_MAX} files at once")));
    }
    for path in paths {
        let path = path.trim();
        if path.is_empty() || !std::path::Path::new(path).is_file() {
            return Err(OmniError::InvalidInput(format!("not a file: {path}")));
        }
    }
    Ok(())
}

/// Sends the files album by album: `send` gets a file's place, whether it is the first (the caption and the
/// answer go with it) and its album. The first that fails stops the rest; what went stays, and the caller
/// is told which ones, or a second press would send them again.
pub(crate) fn send_in_albums(
    shown: &[bool],
    mut send: impl FnMut(usize, bool, Option<&AttachmentAlbumV1>) -> OmniResult<()>,
) -> OmniResult<SendAttachmentsOutcome> {
    let mut sent = Vec::with_capacity(shown.len());
    for planned in plan_albums(shown) {
        let marks = album_marks(planned.len());
        for (index, album) in planned.into_iter().zip(marks) {
            match send(index, sent.is_empty(), album.as_ref()) {
                Ok(()) => sent.push(index),
                Err(error) if sent.is_empty() => return Err(error),
                Err(error) => return Ok(SendAttachmentsOutcome { sent, stopped: Some(SendAttachmentsStop { file: index, reason: error }) }),
            }
        }
    }
    Ok(SendAttachmentsOutcome { sent, stopped: None })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_that_fails_stops_the_rest_and_the_ones_that_went_are_named() {
        let send = |fails: usize| {
            let mut firsts = Vec::new();
            let outcome = send_in_albums(&[false, true, false, true], |index, first, _| {
                if index == fails {
                    return Err(OmniError::InvalidInput("bad picture".into()));
                }
                if first {
                    firsts.push(index);
                }
                Ok(())
            });
            (outcome, firsts)
        };
        // Files go before photos here: 0, 2, 1, 3.
        let (outcome, firsts) = send(1);
        let outcome = outcome.unwrap();
        assert_eq!((outcome.sent, firsts), (vec![0, 2], vec![0]));
        let reason = OmniError::InvalidInput("bad picture".into());
        assert_eq!(outcome.stopped, Some(SendAttachmentsStop { file: 1, reason }));
        assert!(send(0).0.is_err(), "nothing went: an ordinary failure");
        assert_eq!(send(9).0.unwrap(), SendAttachmentsOutcome { sent: vec![0, 2, 1, 3], stopped: None });
    }

    #[test]
    fn photos_and_files_go_as_separate_albums_in_the_order_each_kind_first_appears() {
        // file, photo, file, photo → the files' album first (a file came first), then the photos'.
        assert_eq!(plan_albums(&[false, true, false, true]), vec![vec![0, 2], vec![1, 3]]);
        assert_eq!(plan_albums(&[true, false]), vec![vec![0], vec![1]]);
    }

    #[test]
    fn more_than_twelve_files_of_a_kind_are_cut_into_albums_of_twelve() {
        let plan = plan_albums(&[true; 25]);
        assert_eq!(plan.iter().map(Vec::len).collect::<Vec<_>>(), vec![12, 12, 1]);
        assert_eq!(plan.concat(), (0..25).collect::<Vec<_>>());
    }

    #[test]
    fn an_album_of_one_is_a_file_alone_and_others_share_one_id_with_their_places() {
        assert_eq!(album_marks(1), vec![None]);
        let marks: Vec<AttachmentAlbumV1> = album_marks(3).into_iter().map(Option::unwrap).collect();
        assert!(marks.iter().all(|mark| mark.id == marks[0].id && mark.count == 3));
        assert_eq!(marks.iter().map(|mark| mark.index).collect::<Vec<_>>(), vec![0, 1, 2]);
        assert!(omni_protocol::validate_attachment_album_v1(&marks[2]).is_ok());
        assert_ne!(album_marks(2)[0].as_ref().unwrap().id, marks[0].id, "every album its own id");
    }

    #[test]
    fn a_send_is_refused_whole_when_empty_too_big_or_naming_a_missing_file() {
        let dir = std::env::temp_dir().join(format!("omni-albums-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("a.txt");
        std::fs::write(&file, b"a").unwrap();
        let file = file.to_string_lossy().into_owned();

        assert!(check_files_to_send(&[&file, &file]).is_ok());
        assert!(check_files_to_send(&[]).is_err());
        assert!(check_files_to_send(&vec![file.as_str(); SEND_FILES_MAX + 1]).is_err());
        let missing = dir.join("missing.txt").to_string_lossy().into_owned();
        assert!(check_files_to_send(&[&file, &missing]).is_err());
        // A folder is not a file.
        assert!(check_files_to_send(&[&dir.to_string_lossy()]).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
