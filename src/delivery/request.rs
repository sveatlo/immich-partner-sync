use crate::immich::{AssetDetails, Cleanup, UploadKind};
use crate::journal::{JournalError, MotionUpload, Request, State};

use super::live::PreparedLive;
use super::{
    Album, Asset, DeliveryError, Direction, Duplicate, LIVE_PAIR_RESERVE, Outcome, STILL_RESERVE,
    VIDEO_RESERVE, blocked_reason, checked_album, matches_source, recheck_album, recheck_source,
    verify_delivery,
};

const COLLISION: &str = "recipient Live Photo has a partial or changed checksum match";
const UNCONFIRMED_MOTION: &str = "review: cannot prove creation of hidden motion";

impl Direction<'_> {
    pub(super) fn start_request(&self, selected: &Asset) -> Outcome {
        self.deliver(selected, None)
    }

    fn deliver(&self, selected: &Asset, pending: Option<&mut Request>) -> Outcome {
        let Self {
            api,
            sender,
            recipient,
            journal,
            ..
        } = *self;
        let id = &selected.id;
        if let Some(reason) = blocked_reason(selected, sender) {
            return Err(DeliveryError::Hold(reason));
        }
        let album = checked_album(api, sender)?;
        let source = api.asset(&sender.key, id)?;
        if &source.asset != selected {
            return Err(DeliveryError::Hold("source changed"));
        }
        if source.asset.live_photo_video_id.is_some() {
            return self.deliver_live(source, &album, pending);
        }
        let (intended, media) = self.prepare_ordinary(selected, album, source)?;
        let mut new_request;
        let request = match pending {
            Some(request) if request.intent == intended => request,
            Some(request) => return self.review(request, "review: delivery intent changed"),
            None => {
                new_request = journal.start(intended)?;
                &mut new_request
            }
        };
        let duplicate = api.check_duplicate(&recipient.key, id, &request.intent.checksum)?;
        match (duplicate.match_id(), &request.destination) {
            (Some(id), None) => journal.record_match(request, id, None)?,
            (Some(id), Some(previous)) if id == previous => {}
            (None, None) => {}
            _ => return self.review(request, "review: recipient match missing or changed"),
        }
        if matches!(duplicate, Duplicate::Trashed(_)) {
            return Err(DeliveryError::Hold("recipient match is trashed"));
        }
        if let Err(error) = recheck_source(api, sender, &request.intent) {
            if request.destination.is_none() {
                journal.advance(request, State::Cleaned, None)?;
            }
            return Err(error);
        }
        match duplicate {
            Duplicate::Absent => {
                let reserve = if selected.kind == "VIDEO" {
                    VIDEO_RESERVE
                } else {
                    STILL_RESERVE
                };
                if let Err(error) = self.require_upload_time(reserve) {
                    journal.advance(request, State::Cleaned, None)?;
                    return Err(error);
                }
                journal.advance(request, State::Uploading, None)?;
                let upload = api
                    .upload(
                        &recipient.key,
                        &media,
                        request.intent.capture,
                        UploadKind::Timeline,
                    )
                    .map_err(|reason| format!("upload outcome unconfirmed: {reason}"))?;
                journal.record_destination(request, upload.id, upload.duplicate)?;
            }
            Duplicate::Found(_) => {}
            Duplicate::Trashed(_) => unreachable!("trashed matches are held before delivery"),
        };
        drop(media);
        self.confirm(request)
    }

    pub(super) fn recover_request(
        &self,
        request: &mut Request,
        selected: Option<&Asset>,
    ) -> Outcome {
        let Some(album) = self.present_album(&request.intent.source.id)? else {
            return self.close_absent(request);
        };
        match request.state {
            State::Pending
                if request.destination.is_none()
                    && request.motion_upload == MotionUpload::NotStarted =>
            {
                return self.review(request, "review: duplicate lookup outcome uncommitted");
            }
            State::Cleaning => {
                return self.review(
                    request,
                    "review: uncertain cleanup and selection is present",
                );
            }
            State::Review => {
                return Err(DeliveryError::Hold(
                    "review: earlier delivery outcome or selection is uncertain",
                ));
            }
            State::Cleaned => return Err(JournalError("unexpected closed request").into()),
            _ => {}
        }
        if album.updated_at != request.intent.album_updated_at {
            return self.review(request, "review: Send album changed since delivery intent");
        }
        let Some(selected) = selected else {
            return Err(DeliveryError::Hold(
                "selection is outside the eligible view",
            ));
        };
        if selected != &request.intent.source {
            return self.review(
                request,
                "review: source selection changed since delivery intent",
            );
        }
        if matches!(request.state, State::Uploading | State::Confirmed)
            && selected.kind == "IMAGE"
            && !selected.is_edited
            && selected.live_photo_video_id.is_none()
        {
            let source = self.api.asset(&self.sender.key, &selected.id)?;
            if !matches_source(&source, &request.intent) {
                return Err(DeliveryError::Hold(
                    "source identity, content or metadata changed",
                ));
            }
            self.prepare_original(&source)?
                .verify_frames()
                .map_err(DeliveryError::Hold)?;
        }
        match request.state {
            State::Pending => self.deliver(selected, Some(request)),
            State::Confirmed => self.clean(request),
            State::Uploading if request.intent.motion.is_some() => self.recover_live_still(request),
            State::Uploading => {
                let id = &request.intent.source.id;
                let found =
                    self.api
                        .check_duplicate(&self.recipient.key, id, &request.intent.checksum)?;
                let Duplicate::Found(destination) = found else {
                    return self.review(request, "review: no active match for uncertain upload");
                };
                if request
                    .destination
                    .as_ref()
                    .is_some_and(|id| id != &destination)
                {
                    return self.review(request, "review: uncertain upload destination changed");
                }
                if request.destination.is_none() {
                    self.journal
                        .record_destination(request, destination, false)?;
                }
                self.confirm(request)
            }
            _ => unreachable!("terminal or uncertain cleanup state handled above"),
        }
    }

    fn deliver_live(
        &self,
        still: AssetDetails,
        album: &Album,
        pending: Option<&mut Request>,
    ) -> Outcome {
        if let Some(request) = pending.as_ref()
            && request.motion_upload == MotionUpload::Unconfirmed
        {
            return Err(DeliveryError::Hold(UNCONFIRMED_MOTION));
        }
        let PreparedLive {
            intent: intended,
            still: still_media,
            motion: motion_media,
        } = self.prepare_live_source(still, album)?;
        let fresh = pending.is_none();
        let mut new_request;
        let request = match pending {
            Some(request) if request.intent == intended => request,
            Some(request) => return self.review(request, "review: Live Photo intent changed"),
            None => {
                new_request = self.journal.start(intended)?;
                &mut new_request
            }
        };
        let matches = self.pair_matches(&request.intent)?;
        if let [Some(still), Some(motion)] = matches.each_ref().map(Duplicate::match_id) {
            if let Some(previous) = &request.destination {
                if previous != still || request.matched_motion.as_deref() != Some(motion) {
                    return self.review(request, "review: recipient pair changed");
                }
            } else {
                if matches!(&request.motion_upload, MotionUpload::Created(id) if id != motion) {
                    return Err(DeliveryError::Hold(COLLISION));
                }
                self.journal.record_match(request, still, Some(motion))?;
            }
            if matches
                .iter()
                .any(|entry| matches!(entry, Duplicate::Trashed(_)))
            {
                return Err(DeliveryError::Hold("recipient match is trashed"));
            }
            return self.confirm(request);
        }
        let motion_id = match (matches, &request.motion_upload) {
            _ if request.destination.is_some() => {
                return self.review(request, "review: recipient pair missing");
            }
            ([Duplicate::Trashed(_), _] | [_, Duplicate::Trashed(_)], MotionUpload::NotStarted) => {
                return self.review(request, "review: partial trashed Live Photo pair");
            }
            ([Duplicate::Absent, Duplicate::Absent], MotionUpload::NotStarted) => {
                if let Err(error) = self.recheck_live_source(&request.intent) {
                    self.journal.advance(request, State::Cleaned, None)?;
                    return Err(error);
                }
                if let Err(error) = self.require_upload_time(LIVE_PAIR_RESERVE) {
                    self.journal.advance(request, State::Cleaned, None)?;
                    return Err(error);
                }
                self.journal.begin_motion(request)?;
                let upload = self
                    .api
                    .upload(
                        &self.recipient.key,
                        &motion_media,
                        request
                            .intent
                            .motion
                            .as_ref()
                            .expect("Live Photo intent")
                            .capture,
                        UploadKind::HiddenMotion,
                    )
                    .map_err(|reason| format!("motion upload outcome unconfirmed: {reason}"))?;
                if upload.duplicate {
                    return self.review(request, UNCONFIRMED_MOTION);
                }
                self.journal
                    .record_created_motion(request, upload.id.clone())?;
                if !matches!(
                    self.pair_matches(&request.intent)?,
                    [Duplicate::Absent, Duplicate::Found(id)] if id == upload.id
                ) {
                    return Err(DeliveryError::Hold(COLLISION));
                }
                upload.id
            }
            ([Duplicate::Absent, Duplicate::Found(motion)], MotionUpload::Created(id))
                if &motion == id =>
            {
                return Err(DeliveryError::Hold(
                    "cannot verify interrupted motion is unclaimed",
                ));
            }
            _ => {
                if fresh {
                    self.journal.advance(request, State::Cleaned, None)?;
                }
                return Err(DeliveryError::Hold(COLLISION));
            }
        };
        drop(motion_media);
        let album = recheck_source(self.api, self.sender, &request.intent)?;
        self.check_recipient_motion(&request.intent, &motion_id)?;
        recheck_album(self.api, self.sender, &album)?;
        self.require_upload_time(VIDEO_RESERVE)?;
        self.journal.advance(request, State::Uploading, None)?;
        let upload = self
            .api
            .upload(
                &self.recipient.key,
                &still_media,
                request.intent.capture,
                UploadKind::LiveStill(&motion_id),
            )
            .map_err(|reason| format!("Live Photo still upload outcome unconfirmed: {reason}"))?;
        self.journal
            .record_destination(request, upload.id, upload.duplicate)?;
        self.confirm(request)
    }

    fn recover_live_still(&self, request: &mut Request) -> Outcome {
        let [Duplicate::Found(still), Duplicate::Found(motion)] =
            self.pair_matches(&request.intent)?
        else {
            return self.review(request, "review: no exact pair for uncertain still upload");
        };
        if request.motion_upload != MotionUpload::Created(motion.clone())
            || request.destination.as_ref().is_some_and(|id| id != &still)
        {
            return self.review(request, "review: Live Photo upload destination changed");
        }
        if request.destination.is_none() {
            self.journal.record_destination(request, still, false)?;
        }
        self.confirm(request)
    }

    fn confirm(&self, request: &mut Request) -> Outcome {
        let destination = request
            .destination
            .as_deref()
            .ok_or(JournalError("missing recipient destination"))?;
        let (new, motion) = match request.state {
            State::Pending => (false, request.matched_motion.as_deref()),
            State::Uploading => {
                let motion = match &request.motion_upload {
                    MotionUpload::Created(id) => Some(id.as_str()),
                    MotionUpload::NotStarted => None,
                    MotionUpload::Unconfirmed => {
                        return Err(JournalError("unconfirmed motion").into());
                    }
                };
                (!request.upload_duplicate, motion)
            }
            _ => return Err(JournalError("unexpected confirmation state").into()),
        };
        if request.intent.motion.is_some() != motion.is_some() {
            return Err(JournalError("recipient motion does not match intent").into());
        }
        if let Some(id) = motion {
            self.verify_live_motion(&request.intent, id)?;
        }
        verify_delivery(
            self.api,
            self.recipient,
            &request.intent,
            destination,
            new,
            motion,
        )?;
        if request.intent.source.kind == "VIDEO" {
            self.verify_playback(destination)?;
        }
        self.journal.advance(request, State::Confirmed, None)?;
        let Some(_) = self.present_album(&request.intent.source.id)? else {
            return self.close_absent(request);
        };
        self.clean(request)
    }

    fn clean(&self, request: &mut Request) -> Outcome {
        self.journal.advance(request, State::Cleaning, None)?;
        let validation = recheck_source(self.api, self.sender, &request.intent).and_then(|start| {
            // A re-add during the source reads must not turn this DELETE into cleanup of a new selection.
            let final_album = recheck_album(self.api, self.sender, &start)?;
            if final_album.album_thumbnail_asset_id.as_ref() == Some(&request.intent.source.id)
                && self.journal.has_recoverable_peer(&request.intent)?
            {
                return Err(DeliveryError::Hold(
                    "cover deferred while a peer delivery can recover",
                ));
            }
            Ok(())
        });
        if let Err(error) = validation {
            self.journal.advance(request, State::Confirmed, None)?;
            return Err(error);
        }
        let outcome = self
            .api
            .remove_selection(
                &self.sender.key,
                &self.sender.send_album_id,
                &request.intent.source.id,
            )
            .map_err(|reason| format!("cleanup outcome unconfirmed: {reason}"))?;
        match outcome {
            Cleanup::Removed => {
                self.journal.advance(request, State::Cleaned, None)?;
                Ok("delivered and cleared")
            }
            Cleanup::Absent => self.close_absent(request),
            Cleanup::Denied => {
                self.journal.advance(request, State::Confirmed, None)?;
                Err(DeliveryError::Failed(
                    "cleanup denied before removing membership".into(),
                ))
            }
        }
    }

    fn close_absent(&self, request: &mut Request) -> Outcome {
        self.journal.advance(request, State::Cleaned, None)?;
        Ok("closed: selection absent")
    }

    fn review(&self, request: &mut Request, reason: &'static str) -> Outcome {
        self.journal.advance(request, State::Review, None)?;
        Err(DeliveryError::Hold(reason))
    }
}
