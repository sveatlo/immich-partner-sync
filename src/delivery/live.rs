use crate::immich::AssetDetails;
use crate::journal::{MotionSource, MotionUpload};
use crate::media::PreparedMedia;

use super::{
    Account, Album, Asset, DeliveryError, Direction, Duplicate, Immich, Intent, LIVE_PAIR_RESERVE,
    Outcome, Request, Spool, State, UploadKind, VIDEO_RESERVE, recheck_album, recheck_source,
    valid_id,
};

const COLLISION: &str = "recipient Live Photo has a partial or changed checksum match";
const UNCONFIRMED_MOTION: &str = "review: cannot prove creation of hidden motion";

impl Direction<'_> {
    pub(super) fn deliver_live(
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
        require_live_version(self.api)?;
        if still.extracted_at() != Some(still.file_created_at)
            || !self
                .api
                .edits(&self.sender.key, &still.asset.id)?
                .is_empty()
        {
            return Err(DeliveryError::Hold(
                "Live Photo still time or edits unverified",
            ));
        }
        let (motion_details, motion) = read_motion(self.api, self.sender, &still.asset)?;
        let still_media = self.prepare_live(&still)?;
        let motion_media = self.prepare_live(&motion_details)?;
        let source_location = still.location();
        let intended = Intent {
            source: still.asset,
            checksum: still.checksum,
            capture: still.file_created_at,
            local_capture: still.local_date_time,
            album_updated_at: album.updated_at.clone(),
            edited_source: None,
            source_location,
            motion: Some(motion),
        };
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
        let motion_id = match (matches, &request.motion_upload) {
            ([Duplicate::Found(still), Duplicate::Found(motion)], receipt) => {
                if let Some(previous) = &request.destination {
                    if previous != &still || request.matched_motion.as_ref() != Some(&motion) {
                        return self.review(request, "review: recipient pair changed");
                    }
                } else {
                    if matches!(receipt, MotionUpload::Created(id) if id != &motion) {
                        return Err(DeliveryError::Hold(COLLISION));
                    }
                    self.journal.record_match(request, &still, Some(&motion))?;
                }
                return self.confirm(request, still, false, Some(&motion));
            }
            _ if request.destination.is_some() => {
                return self.review(request, "review: recipient pair missing");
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
                        motion_details.file_created_at,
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
            .record_destination(request, upload.id.clone(), upload.duplicate)?;
        self.confirm(request, upload.id, !upload.duplicate, Some(&motion_id))
    }

    pub(super) fn recover_live_still(&self, request: &mut Request) -> Outcome {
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
            self.journal
                .record_destination(request, still.clone(), false)?;
        }
        self.confirm(request, still, !request.upload_duplicate, Some(&motion))
    }

    fn prepare_live(&self, source: &AssetDetails) -> Result<PreparedMedia, DeliveryError> {
        let download = self.api.original(&self.sender.key, &source.asset.id)?;
        let spool = Spool::download(download, &source.asset.kind)?;
        if spool.checksum != source.checksum {
            return Err(DeliveryError::Hold("Live Photo source checksum mismatch"));
        }
        let media = spool.classify(source).map_err(DeliveryError::Hold)?;
        media.verify_frames().map_err(DeliveryError::Hold)?;
        Ok(media)
    }

    fn pair_matches(&self, intent: &Intent) -> Result<[Duplicate; 2], DeliveryError> {
        let motion = intent.motion.as_ref().expect("Live Photo intent");
        Ok(self.api.check_duplicates(
            &self.recipient.key,
            [
                (&intent.source.id, &intent.checksum),
                (&motion.asset.id, &motion.checksum),
            ],
        )?)
    }

    fn recheck_live_source(&self, intent: &Intent) -> Result<(), DeliveryError> {
        let album = recheck_source(self.api, self.sender, intent)?;
        recheck_album(self.api, self.sender, &album)
    }

    fn check_recipient_motion(&self, intent: &Intent, id: &str) -> Result<(), DeliveryError> {
        let motion = intent.motion.as_ref().expect("Live Photo intent");
        let details = self.api.asset(&self.recipient.key, id)?;
        let asset = &details.asset;
        if id == motion.asset.id
            || asset.id != id
            || asset.owner_id != self.recipient.user_id
            || asset.kind != "VIDEO"
            || details.checksum != motion.checksum
            || asset.visibility != "hidden"
            || asset.is_trashed
            || asset.is_offline
            || asset.is_edited
            || asset.live_photo_video_id.is_some()
            || details.is_stacked()
        {
            return Err(DeliveryError::Hold(
                "recipient match is not the expected hidden motion",
            ));
        }
        Ok(())
    }

    pub(super) fn verify_live_motion(
        &self,
        intent: &Intent,
        id: &str,
    ) -> Result<(), DeliveryError> {
        self.check_recipient_motion(intent, id)?;
        self.verify_playback(id)?;
        self.check_recipient_motion(intent, id)
    }
}

pub(super) fn require_live_version(api: &Immich) -> Result<(), DeliveryError> {
    if !api.is_v4_0_1()? {
        return Err(DeliveryError::Hold(
            "unverified Immich version for Live Photos",
        ));
    }
    Ok(())
}

pub(super) fn read_motion(
    api: &Immich,
    sender: &Account,
    still: &Asset,
) -> Result<(AssetDetails, MotionSource), DeliveryError> {
    let id = still
        .live_photo_video_id
        .as_deref()
        .filter(|id| valid_id(id) && *id != still.id)
        .ok_or(DeliveryError::Hold("invalid source motion ID"))?;
    let details = api.asset(&sender.key, id)?;
    let snapshot = motion_snapshot(&details);
    if !snapshot.matches_still(still)
        || details.is_stacked()
        || details.extracted_at() != Some(details.file_created_at)
        || !api.edits(&sender.key, id)?.is_empty()
    {
        return Err(DeliveryError::Hold(
            "source hidden motion state or edits unverified",
        ));
    }
    Ok((details, snapshot))
}

fn motion_snapshot(details: &AssetDetails) -> MotionSource {
    MotionSource {
        asset: details.asset.clone(),
        checksum: details.checksum.clone(),
        capture: details.file_created_at,
        local_capture: details.local_date_time,
        location: details.location(),
    }
}
