use std::collections::{BTreeSet, VecDeque};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{Account, Config, valid_id};
use crate::edits::EditPlan;
use crate::immich::{Album, Asset, AssetDetails, Duplicate, Immich};
use crate::journal::{EditedSource, Intent, Journal, JournalError};
use crate::media::{PreparedMedia, Spool};

mod live;
mod request;

const PAGE_SIZE: usize = 50;
const MAX_SELECTION: usize = 5_000;
const UNSTABLE: &str = "unstable selection";

const STILL_RESERVE: Duration = Duration::from_secs(300);
const VIDEO_RESERVE: Duration = Duration::from_secs(450);
const LIVE_PAIR_RESERVE: Duration = Duration::from_secs(750);

struct ApplyBudget {
    cutoff: Instant,
}

impl ApplyBudget {
    fn allows_upload(&self, now: Instant, reserve: Duration) -> bool {
        self.cutoff
            .checked_duration_since(now)
            .is_some_and(|remaining| remaining >= reserve)
    }
}

pub fn run(config: &Config, journal: Option<&Journal>, started: Instant) -> Result<(), ()> {
    let budget = config.apply_budget_seconds.map(|seconds| ApplyBudget {
        cutoff: started + Duration::from_secs(seconds.get().into()),
    });
    let mut routes = [
        ("A->B", &config.a, &config.b),
        ("B->A", &config.b, &config.a),
    ];
    // A deadline can kill the process before the first route finishes.
    if let Some(journal) = journal
        && journal
            .take_reverse_first()
            .map_err(|error| eprintln!("journal: {}", error.0))?
    {
        routes.reverse();
    }
    let api = Immich::new(config.origin.clone()).map_err(|reason| eprintln!("{reason}"))?;
    let mut identities_ok = true;
    for (label, account) in [("A", &config.a), ("B", &config.b)] {
        let result = api.who_am_i(&account.key).and_then(|user| {
            (user.id == account.user_id)
                .then_some(())
                .ok_or_else(|| "identity mismatch".into())
        });
        if let Err(reason) = result {
            eprintln!("account {label}: {reason}");
            identities_ok = false;
        }
    }
    if !identities_ok {
        return Err(());
    }

    let mut failed = false;
    for (route, sender, recipient) in routes {
        match selection(&api, sender) {
            Ok((album, items)) => match journal {
                Some(journal) => {
                    let direction = Direction {
                        api: &api,
                        sender,
                        recipient,
                        journal,
                        budget: budget.as_ref(),
                    };
                    failed |= direction
                        .apply(route, items, album.album_thumbnail_asset_id)
                        .map_err(|error| eprintln!("journal: {}", error.0))?;
                }
                None => report(route, sender, &items),
            },
            Err(reason) => {
                eprintln!("{route} skipped: {reason}");
                failed = true;
            }
        }
    }
    if failed { Err(()) } else { Ok(()) }
}

enum DeliveryError {
    Hold(&'static str),
    Failed(String),
    Journal(JournalError),
}

impl From<JournalError> for DeliveryError {
    fn from(error: JournalError) -> Self {
        Self::Journal(error)
    }
}

impl From<String> for DeliveryError {
    fn from(reason: String) -> Self {
        Self::Failed(reason)
    }
}

type Outcome = Result<&'static str, DeliveryError>;

struct Direction<'a> {
    api: &'a Immich,
    sender: &'a Account,
    recipient: &'a Account,
    journal: &'a Journal,
    budget: Option<&'a ApplyBudget>,
}

impl Direction<'_> {
    fn require_upload_time(&self, reserve: Duration) -> Result<(), DeliveryError> {
        if self
            .budget
            .is_some_and(|budget| !budget.allows_upload(Instant::now(), reserve))
        {
            return Err(DeliveryError::Hold("not enough apply time to start upload"));
        }
        Ok(())
    }

    fn apply(
        &self,
        route: &str,
        items: Vec<Asset>,
        mut cover: Option<String>,
    ) -> Result<bool, JournalError> {
        let mut active = self.journal.active(&self.sender.user_id)?;
        let mut failed = false;
        let (mut recoveries, fresh): (Vec<_>, Vec<_>) = items
            .into_iter()
            .partition(|item| active.contains_key(&item.id));
        let mut fresh = VecDeque::from(fresh);
        let mut refresh_cover = !recoveries.is_empty();
        // A cover removal can invalidate the revision recorded by another recovery.
        recoveries.sort_by_key(|item| cover.as_ref() == Some(&item.id));
        for item in recoveries {
            let mut request = active.remove(&item.id).expect("journaled recovery");
            failed |= print_outcome(
                route,
                &item.id,
                self.recover_request(&mut request, Some(&item)),
            )?;
        }
        for (id, mut request) in active {
            failed |= print_outcome(route, &id, self.recover_request(&mut request, None))?;
        }

        while !fresh.is_empty() {
            if refresh_cover {
                cover = match checked_album(self.api, self.sender) {
                    Ok(album) => album.album_thumbnail_asset_id,
                    Err(reason) => {
                        eprintln!(
                            "{route} remaining requests deferred: cover refresh failed: {reason}"
                        );
                        return Ok(true);
                    }
                };
            }
            // Start the cover before journaling new intents against its album revision.
            let cover_index = cover
                .as_ref()
                .and_then(|id| fresh.iter().position(|item| &item.id == id));
            let item = fresh
                .remove(cover_index.unwrap_or(0))
                .expect("remaining selection");
            failed |= print_outcome(route, &item.id, self.start_request(&item))?;
            refresh_cover = cover_index.is_some();
        }
        Ok(failed)
    }

    fn prepare_ordinary(
        &self,
        selected: &Asset,
        album: Album,
        source: AssetDetails,
    ) -> Result<(Intent, PreparedMedia), DeliveryError> {
        let Self { api, sender, .. } = *self;
        let id = &selected.id;
        let edits = api.edits(&sender.key, id)?;
        let edited_source = match selected.is_edited {
            true => Some(EditedSource {
                checksum: source.checksum.clone(),
                plan: EditPlan::parse(edits).ok_or(DeliveryError::Hold(
                    "edited instructions unsupported or unverified",
                ))?,
            }),
            false if edits.is_empty() => None,
            false => return Err(DeliveryError::Hold("source edited state is inconsistent")),
        };
        if source.extracted_at() != Some(source.file_created_at) {
            return Err(DeliveryError::Hold("source capture time unverified"));
        }
        if edited_source.is_some() {
            require_edit_version(api)?;
        }
        let source_location = source.location();
        let original = self.prepare_original(&source)?;
        let media = if let Some(edited) = &edited_source {
            let rendered = original
                .render(
                    &edited.plan,
                    source.file_created_at,
                    source.local_date_time,
                    source_location,
                )
                .map_err(DeliveryError::Hold)?;
            if rendered.checksum() == source.checksum {
                return Err(DeliveryError::Hold(
                    "edited rendition matches the source checksum",
                ));
            }
            rendered
        } else {
            original.verify_frames().map_err(DeliveryError::Hold)?;
            original
        };
        let intended = Intent {
            source: source.asset,
            checksum: media.checksum().into(),
            capture: source.file_created_at,
            local_capture: source.local_date_time,
            album_updated_at: album.updated_at,
            source_location,
            edited_source,
            motion: None,
        };
        Ok((intended, media))
    }

    fn prepare_original(&self, source: &AssetDetails) -> Result<PreparedMedia, DeliveryError> {
        let download = self.api.original(&self.sender.key, &source.asset.id)?;
        let spool = Spool::download(download, &source.asset.kind)?;
        if spool.checksum != source.checksum {
            return Err(DeliveryError::Hold("source checksum mismatch"));
        }
        spool.classify(source, None).map_err(DeliveryError::Hold)
    }

    fn verify_playback(&self, id: &str) -> Result<(), DeliveryError> {
        let playback = Spool::download(self.api.playback(&self.recipient.key, id)?, "VIDEO")?;
        playback.verify_video_frames().map_err(DeliveryError::Hold)
    }

    fn present_album(&self, id: &str) -> Result<Option<Album>, DeliveryError> {
        let start = checked_album(self.api, self.sender)?;
        // Unlike the outbox search, this endpoint includes hidden, locked and trashed memberships.
        let present =
            self.api
                .selection_present(&self.sender.key, &self.sender.send_album_id, id)?;
        let end = checked_album(self.api, self.sender)?;
        if !same_album_revision(&start, &end) {
            return Err(DeliveryError::Hold(UNSTABLE));
        }
        Ok(present.then_some(end))
    }
}

fn print_outcome(route: &str, id: &str, result: Outcome) -> Result<bool, JournalError> {
    match result {
        Ok(outcome) => println!("{route} {id} {outcome}"),
        Err(DeliveryError::Hold(reason)) => println!("{route} {id} pending: {reason}"),
        Err(DeliveryError::Failed(reason)) => {
            eprintln!("{route} {id} pending: {reason}");
            return Ok(true);
        }
        Err(DeliveryError::Journal(error)) => return Err(error),
    }
    Ok(false)
}

fn verify_delivery(
    api: &Immich,
    recipient: &Account,
    intent: &Intent,
    id: &str,
    new: bool,
    motion: Option<&str>,
) -> Result<(), DeliveryError> {
    let deadline = Instant::now() + Duration::from_secs(8);
    loop {
        let copy = api.asset(&recipient.key, id)?;
        let asset = &copy.asset;
        if id == intent.source.id
            || asset.id != id
            || asset.owner_id != recipient.user_id
            || asset.kind != intent.source.kind
            || copy.checksum != intent.checksum
        {
            return Err(DeliveryError::Failed(
                "recipient asset identity or checksum mismatch".into(),
            ));
        }
        if asset.visibility != "timeline"
            || asset.is_trashed
            || asset.is_offline
            || asset.live_photo_video_id.as_deref() != motion
            || copy.is_non_primary_stack_member()
            || (new && asset.is_edited)
        {
            return Err(DeliveryError::Hold(
                "recipient match is not an active timeline asset with the expected association",
            ));
        }
        if !new && !copy.has_exif_row() {
            return Err(DeliveryError::Hold("recipient match has no EXIF row"));
        }
        // Re-importing the same original can restore EXIF subseconds missing from the sender's row.
        let restored_precision = intent.source.kind == "IMAGE"
            && intent.edited_source.is_none()
            && intent.motion.is_none()
            && intent.capture.timestamp_subsec_nanos() == 0
            && copy.file_created_at.timestamp() == intent.capture.timestamp();
        if !new
            || (copy.extracted_at() == Some(copy.file_created_at)
                && (copy.file_created_at == intent.capture || restored_precision)
                && copy.local_day() == intent.local_capture.date_naive())
        {
            if api.on_timeline(&recipient.key, asset)? {
                return Ok(());
            }
            if !new {
                return Err(DeliveryError::Hold(
                    "recipient match is absent from the timeline",
                ));
            }
        }
        if Instant::now() >= deadline {
            return Err(DeliveryError::Failed(
                "recipient extraction, capture time or timeline unverified".into(),
            ));
        }
        thread::sleep(Duration::from_millis(250));
    }
}

fn require_edit_version(api: &Immich) -> Result<(), DeliveryError> {
    if !api.is_v4_0_1()? {
        return Err(DeliveryError::Hold("unverified Immich version for edits"));
    }
    Ok(())
}

impl Direction<'_> {
    fn recheck_source_and_album(
        &self,
        intent: &Intent,
        recipient_motion: Option<&str>,
    ) -> Result<Album, DeliveryError> {
        let start = recheck_source(self.api, self.sender, intent)?;
        if let Some(id) = recipient_motion {
            self.check_recipient_motion(intent, id)?;
        }
        // A re-add during these reads must not authorize upload or cleanup of a new selection.
        recheck_album(self.api, self.sender, &start)
    }
}

fn recheck_source(api: &Immich, sender: &Account, intent: &Intent) -> Result<Album, DeliveryError> {
    if intent.edited_source.is_some() {
        require_edit_version(api)?;
    }
    let id = &intent.source.id;
    let start = checked_album(api, sender)?;
    if start.updated_at != intent.album_updated_at {
        return Err(DeliveryError::Hold(
            "review: Send album changed since delivery intent",
        ));
    }
    let page = api.album_item(&sender.key, &sender.send_album_id, id)?;
    if page.count != 1
        || !matches!(page.items.as_slice(), [item] if item == &intent.source)
        || page.next_cursor.is_some()
        || page.next_page.is_some()
    {
        return Err(DeliveryError::Hold("exact selection no longer verified"));
    }
    recheck_album(api, sender, &start)?;
    let current = api.asset(&sender.key, id)?;
    if !matches_source(&current, intent) {
        return Err(DeliveryError::Hold(
            "source identity, content or metadata changed",
        ));
    }
    let edits = api.edits(&sender.key, id)?;
    let unchanged = match &intent.edited_source {
        Some(source) => EditPlan::parse(edits).as_ref() == Some(&source.plan),
        None => edits.is_empty(),
    };
    if !unchanged {
        return Err(DeliveryError::Hold("source edits changed"));
    }
    if let Some(expected) = &intent.motion {
        live::require_live_version(api)?;
        let (_, motion) = live::read_motion(api, sender, &current.asset)?;
        if motion != *expected {
            return Err(DeliveryError::Hold(
                "source motion identity, content or metadata changed",
            ));
        }
        let still = api.asset(&sender.key, id)?;
        if !matches_source(&still, intent) {
            return Err(DeliveryError::Hold(
                "source still changed while rechecking motion",
            ));
        }
    }
    Ok(start)
}

fn matches_source(current: &AssetDetails, intent: &Intent) -> bool {
    current.asset == intent.source
        && current.checksum == intent.source_checksum()
        && current.file_created_at == intent.capture
        && current.local_date_time == intent.local_capture
        && current.extracted_at() == Some(intent.capture)
        && current.location() == intent.source_location
}

fn recheck_album(api: &Immich, sender: &Account, start: &Album) -> Result<Album, DeliveryError> {
    let final_album = checked_album(api, sender)?;
    if !same_album_revision(start, &final_album) {
        return Err(DeliveryError::Hold(UNSTABLE));
    }
    Ok(final_album)
}

fn checked_album(api: &Immich, sender: &Account) -> Result<Album, String> {
    let album = api.album(&sender.key, &sender.send_album_id)?;
    let owner_matches = matches!(album.album_users.as_slice(), [owner]
        if owner.role == "owner" && owner.user.id == sender.user_id);
    if album.id != sender.send_album_id || album.shared || album.has_shared_link || !owner_matches {
        return Err("not the configured private album for this account".into());
    }
    Ok(album)
}

fn selection(api: &Immich, sender: &Account) -> Result<(Album, Vec<Asset>), String> {
    let start = checked_album(api, sender)?;
    if start.asset_count > MAX_SELECTION {
        return Err("selection too large".into());
    }
    let mut seen_ids = BTreeSet::new();
    let mut seen_cursors = BTreeSet::new();
    let mut cursor = None;
    let mut items = Vec::with_capacity(start.asset_count);
    loop {
        let page = api.album_page(
            &sender.key,
            &sender.send_album_id,
            PAGE_SIZE,
            cursor.as_deref(),
        )?;
        if page.count != page.items.len()
            || page.count > PAGE_SIZE
            || items.len() + page.count > start.asset_count
            || page.next_page.is_some()
        {
            return Err(UNSTABLE.into());
        }
        for item in page.items {
            if item.is_trashed
                || !matches!(item.visibility.as_str(), "timeline" | "archive")
                || !valid_id(&item.id)
                || !seen_ids.insert(item.id.clone())
            {
                return Err(UNSTABLE.into());
            }
            items.push(item);
        }

        let Some(next) = page.next_cursor else { break };
        if page.count != PAGE_SIZE
            || items.len() >= start.asset_count
            || next.is_empty()
            || next.len() > 1024
            || !seen_cursors.insert(next.clone())
        {
            return Err(UNSTABLE.into());
        }
        cursor = Some(next);
    }
    if items.len() != start.asset_count {
        return Err(UNSTABLE.into());
    }
    if !same_album_revision(&start, &checked_album(api, sender)?) {
        return Err(UNSTABLE.into());
    }
    Ok((start, items))
}

fn same_album_revision(start: &Album, end: &Album) -> bool {
    start.asset_count == end.asset_count
        && start.updated_at == end.updated_at
        && start.last_modified_asset_timestamp == end.last_modified_asset_timestamp
}

fn report(route: &str, sender: &Account, items: &[Asset]) {
    let mut blocked = 0;
    for item in items {
        if let Some(reason) = blocked_reason(item, sender) {
            println!("{route} {} blocked: {reason}", item.id);
            blocked += 1;
        } else {
            println!("{route} {} potential-candidate", item.id);
        }
    }
    println!(
        "{route} dry-run: {} potential candidates, {blocked} blocked",
        items.len() - blocked
    );
}

fn blocked_reason(item: &Asset, sender: &Account) -> Option<&'static str> {
    if item.owner_id != sender.user_id {
        Some("foreign owner")
    } else if item.is_offline {
        Some("unavailable source")
    } else if item.live_photo_video_id.is_some() && (item.is_edited || item.kind != "IMAGE") {
        Some("unsupported Live Photo still")
    } else if item.is_edited && item.kind != "IMAGE" {
        Some("unsupported edited asset type")
    } else if !matches!(item.kind.as_str(), "IMAGE" | "VIDEO") {
        Some("unsupported asset type")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn upload_budget_admits_exact_reserve_but_not_one_millisecond_late() {
        let start = Instant::now();
        let budget = ApplyBudget {
            cutoff: start + Duration::from_secs(900),
        };
        for (elapsed, reserve) in [
            (600, STILL_RESERVE),
            (450, VIDEO_RESERVE),
            (150, LIVE_PAIR_RESERVE),
        ] {
            let boundary = start + Duration::from_secs(elapsed);
            assert!(budget.allows_upload(boundary, reserve));
            assert!(!budget.allows_upload(boundary + Duration::from_millis(1), reserve));
        }
        assert!(!budget.allows_upload(start + Duration::from_secs(451), VIDEO_RESERVE));
    }
}
