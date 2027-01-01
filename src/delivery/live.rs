use crate::immich::AssetDetails;
use crate::journal::MotionSource;
use crate::media::PreparedMedia;

use super::{
    Account, Album, Asset, DeliveryError, Direction, Duplicate, Immich, Intent, Spool,
    recheck_album, recheck_source, valid_id,
};

pub(super) struct PreparedLive {
    pub(super) intent: Intent,
    pub(super) still: PreparedMedia,
    pub(super) motion: PreparedMedia,
}

impl Direction<'_> {
    pub(super) fn prepare_live_source(
        &self,
        still: AssetDetails,
        album: &Album,
    ) -> Result<PreparedLive, DeliveryError> {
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
        Ok(PreparedLive {
            intent: intended,
            still: still_media,
            motion: motion_media,
        })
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

    pub(super) fn pair_matches(&self, intent: &Intent) -> Result<[Duplicate; 2], DeliveryError> {
        let motion = intent.motion.as_ref().expect("Live Photo intent");
        Ok(self.api.check_duplicates(
            &self.recipient.key,
            [
                (&intent.source.id, &intent.checksum),
                (&motion.asset.id, &motion.checksum),
            ],
        )?)
    }

    pub(super) fn recheck_live_source(&self, intent: &Intent) -> Result<(), DeliveryError> {
        let album = recheck_source(self.api, self.sender, intent)?;
        recheck_album(self.api, self.sender, &album).map(|_| ())
    }

    pub(super) fn check_recipient_motion(
        &self,
        intent: &Intent,
        id: &str,
    ) -> Result<(), DeliveryError> {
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
