use std::collections::{BTreeSet, VecDeque};
use std::thread;
use std::time::{Duration, Instant};

use crate::config::{Account, Config, valid_id};
use crate::edits::EditPlan;
use crate::immich::{Album, Asset, AssetDetails, Cleanup, Duplicate, Immich, UploadKind};
use crate::journal::{EditedSource, Intent, Journal, JournalError, MotionUpload, Request, State};
use crate::media::{PreparedMedia, Spool};

mod live;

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
            failed |= print_outcome(route, &item.id, self.recover(&mut request, Some(&item)))?;
        }
        for (id, mut request) in active {
            failed |= print_outcome(route, &id, self.recover(&mut request, None))?;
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
            failed |= print_outcome(route, &item.id, self.deliver(&item, None))?;
            refresh_cover = cover_index.is_some();
        }
        Ok(failed)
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
        if matches!(duplicate, Duplicate::Trashed) {
            if request.destination.is_none() {
                journal.advance(request, State::Cleaned, None)?;
            }
            return Err(DeliveryError::Hold("recipient match is trashed"));
        }
        match (&duplicate, &request.destination) {
            (Duplicate::Found(id), None) => journal.record_match(request, id, None)?,
            (Duplicate::Found(id), Some(previous)) if id == previous => {}
            (Duplicate::Absent, None) => {}
            _ => return self.review(request, "review: recipient match missing or changed"),
        }
        if let Err(error) = recheck_source(api, sender, &request.intent) {
            if request.destination.is_none() {
                journal.advance(request, State::Cleaned, None)?;
            }
            return Err(error);
        }
        let (destination, new) = match duplicate {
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
                journal.record_destination(request, upload.id.clone(), upload.duplicate)?;
                (upload.id, !upload.duplicate)
            }
            Duplicate::Found(id) => (id, false),
            Duplicate::Trashed => unreachable!("trashed matches are held before delivery"),
        };
        drop(media);
        self.confirm(request, destination, new, None)
    }

    fn prepare_original(&self, source: &AssetDetails) -> Result<PreparedMedia, DeliveryError> {
        let download = self.api.original(&self.sender.key, &source.asset.id)?;
        let spool = Spool::download(download, &source.asset.kind)?;
        if spool.checksum != source.checksum {
            return Err(DeliveryError::Hold("source checksum mismatch"));
        }
        spool.classify(source).map_err(DeliveryError::Hold)
    }

    fn recover(&self, request: &mut Request, selected: Option<&Asset>) -> Outcome {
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
                        .record_destination(request, destination.clone(), false)?;
                }
                self.confirm(request, destination, !request.upload_duplicate, None)
            }
            _ => unreachable!("terminal or uncertain cleanup state handled above"),
        }
    }

    fn verify_playback(&self, id: &str) -> Result<(), DeliveryError> {
        let playback = Spool::download(self.api.playback(&self.recipient.key, id)?, "VIDEO")?;
        playback.verify_video_frames().map_err(DeliveryError::Hold)
    }

    fn confirm(
        &self,
        request: &mut Request,
        destination: String,
        new: bool,
        motion: Option<&str>,
    ) -> Outcome {
        if let Some(id) = motion {
            self.verify_live_motion(&request.intent, id)?;
        }
        verify_delivery(
            self.api,
            self.recipient,
            &request.intent,
            &destination,
            new,
            motion,
        )?;
        if request.intent.source.kind == "VIDEO" {
            self.verify_playback(&destination)?;
        }
        self.journal
            .advance(request, State::Confirmed, Some(destination))?;
        let Some(_) = self.present_album(&request.intent.source.id)? else {
            return self.close_absent(request);
        };
        self.clean(request)
    }

    fn clean(&self, request: &mut Request) -> Outcome {
        if self.journal.has_recoverable_peer(&request.intent)?
            && checked_album(self.api, self.sender)?
                .album_thumbnail_asset_id
                .as_ref()
                == Some(&request.intent.source.id)
        {
            return Err(DeliveryError::Hold(
                "cover deferred while a peer delivery can recover",
            ));
        }
        self.journal.advance(request, State::Cleaning, None)?;
        let validation = recheck_source(self.api, self.sender, &request.intent).and_then(|start| {
            // A re-add during the source reads must not turn this DELETE into cleanup of a new selection.
            recheck_album(self.api, self.sender, &start)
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

    fn close_absent(&self, request: &mut Request) -> Outcome {
        self.journal.advance(request, State::Cleaned, None)?;
        Ok("closed: selection absent")
    }

    fn review(&self, request: &mut Request, reason: &'static str) -> Outcome {
        self.journal.advance(request, State::Review, None)?;
        Err(DeliveryError::Hold(reason))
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
        if !new
            || (copy.extracted_at() == Some(intent.capture)
                && copy.file_created_at == intent.capture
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

fn recheck_album(api: &Immich, sender: &Account, start: &Album) -> Result<(), DeliveryError> {
    if !same_album_revision(start, &checked_album(api, sender)?) {
        return Err(DeliveryError::Hold(UNSTABLE));
    }
    Ok(())
}

fn checked_album(api: &Immich, sender: &Account) -> Result<Album, String> {
    let album = api.album(&sender.key, &sender.send_album_id)?;
    let owner_matches = matches!(album.album_users.as_slice(), [owner]
        if owner.role == "owner" && owner.user.id == sender.user_id);
    if album.id != sender.send_album_id
        || album.album_name != "Send"
        || album.shared
        || album.has_shared_link
        || !owner_matches
    {
        return Err("not a private Send album for this account".into());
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
