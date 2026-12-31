use infinidysk_core::{ItemId, ItemKind};
use infinidysk_db::{
    CheckVerdict, Db, Finish, HealthCheck, HealthFilter, HealthResult, HealthState, HealthStatus,
    Item, Recheck, Repair,
};

/// A finished job stores its files' first health checks with its output.
/// The replacement cap: per media and Arr instance, all or nothing for a pack, an
/// unfinished attempt counted once, a user's grant past it, and successor links.
pub(super) async fn replacement_cap(db: &Db, arr: uuid::Uuid) {
    use infinidysk_db::replacements::{Admission, REPLACEMENT_WINDOW_MS};
    const W: i64 = REPLACEMENT_WINDOW_MS;
    let begin = |item: ItemId, ids: &'static [i64], at: i64| {
        db.begin_replacement(item, "/content/x.mkv", arr, "episode", ids, false, at)
    };
    let allowed = |admission| match admission {
        Admission::Allowed { attempt, .. } => attempt,
        other => panic!("{other:?}"),
    };
    let first_file = ItemId::new();
    let first = allowed(begin(first_file, &[1, 2], 10).await.expect("begin"));
    assert_eq!(
        begin(first_file, &[1, 2], 11).await.expect("begin"),
        Admission::Allowed {
            attempt: first,
            new: false,
            granted: false,
            reservation: None,
        },
        "an unfinished attempt is used again, not counted twice"
    );
    db.requested_replacement(first, 12).await.expect("update");
    for at in [20, 30] {
        let attempt = allowed(begin(ItemId::new(), &[1], at).await.expect("begin"));
        db.requested_replacement(attempt, at).await.expect("update");
    }
    assert_eq!(
        begin(ItemId::new(), &[3, 1], 40).await.expect("begin"),
        Admission::Capped { until: 10 + W },
        "episode 1 had 3 attempts; the oldest leaves the window first"
    );
    allowed(
        db.begin_replacement(
            ItemId::new(),
            "/p",
            uuid::Uuid::now_v7(),
            "episode",
            &[1],
            false,
            40,
        )
        .await
        .expect("begin"),
    );

    // An unfinished attempt resumed for more episodes needs room for the new ones.
    let resumed = ItemId::new();
    let unfinished = allowed(begin(resumed, &[3], 41).await.expect("begin"));
    assert!(matches!(
        begin(resumed, &[3, 1], 42).await.expect("begin"),
        Admission::Capped { .. }
    ));
    assert!(
        matches!(
            db.begin_replacement(
                resumed,
                "/p",
                uuid::Uuid::now_v7(),
                "episode",
                &[3],
                false,
                43
            )
            .await
            .expect("begin"),
            Admission::Allowed { new: true, .. }
        ),
        "another Arr starts its own attempt"
    );
    assert_eq!(
        begin(resumed, &[3], 43).await.expect("begin"),
        Admission::Allowed {
            attempt: unfinished,
            new: false,
            granted: false,
            reservation: None,
        },
        "another Arr's newer attempt does not hide this one's"
    );
    db.requested_replacement(unfinished, 44)
        .await
        .expect("update");

    let late = ItemId::new();
    allowed(begin(late, &[1], 10 + W).await.expect("begin"));
    assert!(
        matches!(
            begin(ItemId::new(), &[1], 11 + W).await.expect("begin"),
            Admission::Capped { until } if until == 20 + W
        ),
        "an unfinished attempt counts"
    );

    // The user's grant lets the next repair past the cap, once.
    let granted = ItemId::new();
    assert!(
        db.grant_replacement(granted, "/g", 21 + W)
            .await
            .expect("grant")
    );
    assert!(
        !db.grant_replacement(granted, "/g", 22 + W)
            .await
            .expect("grant")
    );
    let Admission::Allowed {
        attempt: grant,
        new: false,
        granted: true,
        reservation: None,
    } = begin(granted, &[1], 23 + W).await.expect("begin")
    else {
        panic!("the grant is used");
    };
    db.requested_replacement(grant, 23 + W)
        .await
        .expect("update");
    assert!(matches!(
        begin(granted, &[1], 24 + W).await.expect("begin"),
        Admission::Capped { .. }
    ));

    // A file for episode 1 alone replaces the attempts for episode 1 alone, once; the
    // pack of episodes 1 and 3 waits for a file that covers both.
    let pack = ItemId::new();
    let pack_attempt = allowed(
        db.begin_replacement(pack, "/pack", arr, "episode", &[3, 4], false, 24 + W)
            .await
            .expect("begin"),
    );
    let successor = ItemId::new();
    let linked = db
        .link_replacement(arr, "episode", &[1, 3], successor, 25 + W, "job")
        .await
        .expect("link");
    let items: Vec<_> = linked.iter().map(|r| r.item).collect();
    assert_eq!(items.len(), 4, "the attempts in the window: {items:?}");
    assert!(items.contains(&late) && items.contains(&granted) && items.contains(&resumed));
    assert!(!items.contains(&first_file), "outside the window");
    assert!(!items.contains(&pack), "episode 4 is not covered");
    assert_eq!(
        db.link_replacement(arr, "episode", &[1], successor, 26 + W, "job")
            .await
            .expect("link"),
        []
    );
    assert!(db.replacement_linked(late).await.expect("query"));
    assert!(!db.replacement_linked(pack).await.expect("query"));
    let other = ItemId::new();
    let linked = db
        .link_replacement(arr, "episode", &[3, 4], other, 26 + W, "job")
        .await
        .expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [pack_attempt]
    );
    // A linked attempt does not grow: the successor vouches only for episodes 3 and 4.
    let Admission::Allowed {
        attempt: after_link,
        new: true,
        ..
    } = db
        .begin_replacement(pack, "/pack", arr, "episode", &[3, 4, 5], false, 26 + W)
        .await
        .expect("begin")
    else {
        panic!("a linked attempt is not used again");
    };
    assert_ne!(after_link, pack_attempt);

    // An import delivered again later links only attempts that started before its file
    // was created; a newer attempt waits for its own successor.
    let replayed = ItemId::new();
    let newer = allowed(begin(replayed, &[6], 30 + W).await.expect("begin"));
    assert_eq!(
        db.link_replacement(arr, "episode", &[6], ItemId::new(), 29 + W, "job")
            .await
            .expect("link"),
        []
    );
    let linked = db
        .link_replacement(arr, "episode", &[6], ItemId::new(), 31 + W, "job")
        .await
        .expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [newer]
    );

    // Each outcome is written once, however often it is reported.
    let report = |at| {
        db.report_replacement(
            successor,
            HealthResult::Healthy,
            |_| "passed".to_owned(),
            at,
        )
    };
    assert_eq!(report(27 + W).await.expect("report"), 4);
    assert_eq!(report(28 + W).await.expect("report"), 0);
    let filter = HealthFilter {
        search: Some("CONTENT/X.MKV"),
        result: None,
    };
    let matches = db.health_checks(filter, 10).await.expect("search");
    assert!(matches.iter().any(|(check, _)| check.item_id == late));
    let rows = db.item_checks(late, 5).await.expect("query");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].repair, rows[0].message.as_deref()),
        (Repair::Replaced, Some("passed"))
    );

    db.prune_replacements(i64::MAX).await.expect("prune");
    allowed(begin(ItemId::new(), &[1], 28 + W).await.expect("begin"));
    db.prune_replacements(i64::MAX).await.expect("prune");
}

/// Charges are per media: media an attempt adds later counts from then, continuing an
/// attempt checks what it newly covers, a charge given back frees its slot, an attempt
/// that tracks a replacement the Arr queued by itself charges nothing, and a recent
/// file's first check is kept for a late import.
/// A file created in the same millisecond as a request is not its successor, even when
/// its import was recorded first; a file whose first check ran past the window reports
/// that check to a file it is linked to later; a successor reported to a file once
/// writes one row, however many of its attempts link to it; a known download links only
/// its own file.
pub(super) async fn replacement_links(db: &Db) {
    use infinidysk_db::replacements::{Admission, REPLACEMENT_WINDOW_MS};
    const W: i64 = REPLACEMENT_WINDOW_MS;
    let arr = uuid::Uuid::now_v7();
    let allowed = |admission| match admission {
        Admission::Allowed { attempt, .. } => attempt,
        other => panic!("{other:?}"),
    };
    let begin = |item: ItemId, ids: &'static [i64], at: i64| {
        db.begin_replacement(item, "/content/z.mkv", arr, "episode", ids, false, at)
    };

    // The import is recorded first, the request starts in the same millisecond, then the
    // import is delivered again: the file was there before the request.
    let tied = ItemId::new();
    let early = ItemId::new();
    let link = |ids: &'static [i64], successor, at| {
        db.link_replacement(arr, "episode", ids, successor, at, "early")
    };
    assert_eq!(link(&[41], early, 5_000).await.expect("link"), []);
    let attempt = allowed(begin(tied, &[41], 5_000).await.expect("begin"));
    assert_eq!(link(&[41], early, 5_000).await.expect("link"), []);
    let resumed = db
        .resume_replacement(tied, arr, "episode", &[41], None, 5_000)
        .await
        .expect("resume");
    assert_eq!(resumed, Some(attempt));
    assert!(!db.replacement_linked(tied).await.expect("query"));
    let linked = link(&[41], ItemId::new(), 5_001).await.expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [attempt]
    );

    // Imports of other media never pair with an attempt, and a pack still needs every
    // piece covered.
    let pack = ItemId::new();
    let pack_attempt = allowed(begin(pack, &[42, 43], 6_000).await.expect("begin"));
    for episode in 44..60 {
        let admission = db
            .begin_replacement(
                ItemId::new(),
                "/o",
                arr,
                "episode",
                &[episode],
                false,
                6_000,
            )
            .await
            .expect("begin");
        allowed(admission);
    }
    let pack_successor = ItemId::new();
    assert_eq!(
        db.link_replacement(arr, "episode", &[42], pack_successor, 6_001, "p")
            .await
            .expect("link"),
        []
    );
    let linked = db
        .link_replacement(arr, "episode", &[42, 43], pack_successor, 6_001, "p")
        .await
        .expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [pack_attempt]
    );

    // An attempt that awaits a known download is replaced only by a file from it.
    let awaiting = ItemId::new();
    let awaited = allowed(begin(awaiting, &[61], 7_000).await.expect("begin"));
    db.await_download(awaited, Some("Grabbed"))
        .await
        .expect("await");
    let link = |successor, download| {
        db.link_replacement(arr, "episode", &[61], successor, 7_001, download)
    };
    assert_eq!(link(ItemId::new(), "other").await.expect("link"), []);
    let linked = link(ItemId::new(), "grabbed").await.expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [awaited]
    );
    // The Arr may name one of our jobs in any form a UUID has; the import names it
    // hyphenated.
    let job = uuid::Uuid::now_v7();
    let compact = ItemId::new();
    let compact_attempt = allowed(begin(compact, &[64], 7_000).await.expect("begin"));
    db.await_download(
        compact_attempt,
        Some(job.simple().to_string().to_ascii_uppercase().as_str()),
    )
    .await
    .expect("await");
    let linked = db
        .link_replacement(
            arr,
            "episode",
            &[64],
            ItemId::new(),
            7_001,
            &job.to_string(),
        )
        .await
        .expect("link");
    assert_eq!(
        linked.iter().map(|r| r.attempt).collect::<Vec<_>>(),
        [compact_attempt]
    );
    // Its import recorded first links when the download becomes known.
    let late = ItemId::new();
    let late_attempt = allowed(begin(late, &[62], 7_000).await.expect("begin"));
    db.link_replacement(arr, "episode", &[62], ItemId::new(), 6_999, "known")
        .await
        .expect("link");
    assert!(!db.replacement_linked(late).await.expect("query"));
    db.await_download(late_attempt, Some("known"))
        .await
        .expect("await");
    assert!(db.replacement_linked(late).await.expect("query"));

    // While the repair waits for the Arr's grab, another download's file links nothing:
    // only the grab the wait finds tells which download replaces the file.
    let waiting = ItemId::new();
    let wait = |item, ids: &'static [i64]| {
        db.begin_waiting_replacement(item, "/content/x.mkv", arr, "episode", ids, 7_000)
    };
    let waited = allowed(wait(waiting, &[70]).await.expect("begin"));
    db.link_replacement(arr, "episode", &[70], ItemId::new(), 7_001, "other")
        .await
        .expect("link");
    assert!(!db.replacement_linked(waiting).await.expect("query"));
    db.await_download(waited, Some("Grabbed"))
        .await
        .expect("await");
    assert!(
        !db.replacement_linked(waiting).await.expect("query"),
        "the other download's file stays unlinked"
    );
    let grabbed = ItemId::new();
    db.link_replacement(arr, "episode", &[70], grabbed, 7_002, "grabbed")
        .await
        .expect("link");
    assert_eq!(
        db.replacement_successor(waited).await.expect("query"),
        Some(grabbed)
    );
    // A wait that found no grab links only a file created after the delete that follows.
    let searched = ItemId::new();
    let search = allowed(wait(searched, &[71]).await.expect("begin"));
    db.link_replacement(arr, "episode", &[71], ItemId::new(), 7_001, "during")
        .await
        .expect("link");
    db.found_no_grab(search, 7_002).await.expect("end");
    assert!(!db.replacement_linked(searched).await.expect("query"));
    let after = ItemId::new();
    db.link_replacement(arr, "episode", &[71], after, 7_003, "after")
        .await
        .expect("link");
    assert_eq!(
        db.replacement_successor(search).await.expect("query"),
        Some(after)
    );

    // The successor's first check ran on day 15, past the window of its creation; its
    // import webhook links it after that, and a later check finds damage.
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let file = Item::child(&content, "day15.mkv", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&file), &[])
        .await
        .expect("insert");
    let day15 = file.created_at + W + 86_400_000;
    let message = |r: HealthResult| format!("{r:?}");
    db.report_replacement(file.id, HealthResult::Healthy, message, day15)
        .await
        .expect("report");
    let replaced = ItemId::new();
    let attempt = allowed(
        begin(replaced, &[63], file.created_at - 1)
            .await
            .expect("begin"),
    );
    db.requested_replacement(attempt, file.created_at - 1)
        .await
        .expect("update");
    db.link_replacement(arr, "episode", &[63], file.id, file.created_at, "d")
        .await
        .expect("link");
    let written = db
        .report_replacement(file.id, HealthResult::Damaged, message, day15 + 1)
        .await
        .expect("report");
    assert_eq!(written, 1);
    let rows = db.item_checks(replaced, 5).await.expect("query");
    assert_eq!(
        (rows[0].result, rows[0].message.as_deref()),
        (HealthResult::Healthy, Some("Healthy")),
        "the first check, not the later one"
    );

    // A second attempt of the same file linked to the same successor writes no second row.
    let again = allowed(
        begin(replaced, &[63], file.created_at - 1)
            .await
            .expect("begin"),
    );
    db.link_replacement(arr, "episode", &[63], file.id, file.created_at, "d")
        .await
        .expect("link");
    assert_eq!(
        db.replacement_successor(again).await.expect("query"),
        Some(file.id)
    );
    assert_eq!(
        db.report_replacement(file.id, HealthResult::Healthy, message, day15 + 2)
            .await
            .expect("report"),
        0
    );
    assert_eq!(db.item_checks(replaced, 5).await.expect("query").len(), 1);

    // A linked successor's verdict is reported in the write that stores it: a damaged
    // successor moves on to its own repair, and no later step reports for it.
    let checked = Item::child(&content, "verdict-report.mkv", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&checked), &[])
        .await
        .expect("insert");
    let earlier = ItemId::new();
    let attempt = allowed(
        begin(earlier, &[72], checked.created_at - 1)
            .await
            .expect("begin"),
    );
    db.link_replacement(arr, "episode", &[72], checked.id, checked.created_at, "v")
        .await
        .expect("link");
    assert_eq!(
        db.replacement_successor(attempt).await.expect("query"),
        Some(checked.id)
    );
    let (_, read) = db.health(checked.id).await.expect("query").expect("file");
    let repairing = HealthStatus {
        state: HealthState::Repairing,
        ..read
    };
    let finish = Finish {
        verdict: Some(CheckVerdict {
            result: HealthResult::Damaged,
            message: |path, result| format!("{path} {result:?}"),
        }),
        ..Finish::default()
    };
    assert!(
        db.finish_health(checked.id, &repairing, Recheck::None, Recheck::None, finish)
            .await
            .expect("finish")
    );
    let rows = db.item_checks(earlier, 5).await.expect("query");
    assert_eq!(
        rows.iter()
            .map(|r| (r.result, r.repair, r.message.as_deref()))
            .collect::<Vec<_>>(),
        [(
            HealthResult::Damaged,
            Repair::Replaced,
            Some(format!("{} Damaged", checked.path).as_str())
        )]
    );
    assert_eq!(
        db.report_replacement(checked.id, HealthResult::Damaged, message, day15 + 3)
            .await
            .expect("report"),
        0,
        "reported once"
    );
    db.prune_replacements(i64::MAX).await.expect("prune");
    db.delete_item(file.id).await.expect("delete");
    db.delete_item(checked.id).await.expect("delete");
}

/// A file the user asked to repair, with an unfinished attempt that charged episode 31 and
/// fills its limit through `arr`.
pub(super) async fn requested_file(db: &Db, name: &str, arr: uuid::Uuid, at: i64) -> Item {
    use infinidysk_db::replacements::{Admission, REPLACEMENT_LIMIT};
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let file = Item::child(&content, name, ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&file), &[])
        .await
        .expect("insert");
    for n in 0..REPLACEMENT_LIMIT {
        let item = if n == 0 { file.id } else { ItemId::new() };
        let admission = db
            .begin_replacement(item, "/q", arr, "episode", &[31], false, at)
            .await
            .expect("begin");
        let Admission::Allowed { attempt, .. } = admission else {
            panic!("capped");
        };
        if n > 0 {
            db.requested_replacement(attempt, at).await.expect("update");
        }
    }
    file
}

/// A health step writes its result only while no repair request arrived since it read
/// the file. A result that ends the repair retires its grant and closes its attempt, whose
/// charge still counts.
pub(super) async fn repair_requests(db: &Db) {
    use infinidysk_db::replacements::Admission;
    let arr = uuid::Uuid::now_v7();
    let at = 1_000;
    let file = requested_file(db, "requested.mkv", arr, at).await;
    let (_, read) = db.health(file.id).await.expect("query").expect("file");
    assert!(db.request_repair(file.id, at).await.expect("request"));
    let row = |message: &str| HealthCheck {
        created_at: at,
        item_id: file.id,
        path: file.path.clone(),
        result: HealthResult::Healthy,
        repair: Repair::None,
        message: Some(message.to_owned()),
    };
    let healthy = HealthStatus {
        state: HealthState::Healthy,
        ..read
    };
    let stale = db
        .finish_health(
            file.id,
            &healthy,
            Recheck::None,
            Recheck::None,
            Finish {
                check: Some(&row("stale")),
                ends_repair: true,
                ..Finish::default()
            },
        )
        .await
        .expect("finish");
    assert!(!stale, "a request made during the step wins");
    assert!(
        !db.set_health(file.id, &healthy, Recheck::None)
            .await
            .expect("set"),
        "a plain write of the older status is refused the same way"
    );
    let (_, current) = db.health(file.id).await.expect("query").expect("file");
    assert_eq!(current.state, HealthState::Repairing);
    assert_eq!(current.repair_request, read.repair_request + 1);
    assert_eq!(db.item_checks(file.id, 5).await.expect("query").len(), 0);
    assert!(
        !db.grant_replacement(file.id, &file.path, at)
            .await
            .expect("grant"),
        "the request keeps its grant"
    );
    let given_up = HealthStatus {
        state: HealthState::ActionNeeded,
        ..current
    };
    assert!(
        db.finish_health(
            file.id,
            &given_up,
            Recheck::None,
            Recheck::None,
            Finish {
                check: Some(&row("ended")),
                ends_repair: true,
                ..Finish::default()
            },
        )
        .await
        .expect("finish")
    );
    let (_, ended) = db.health(file.id).await.expect("query").expect("file");
    assert_eq!(ended.state, HealthState::ActionNeeded);
    assert_eq!(db.item_checks(file.id, 5).await.expect("query").len(), 1);
    assert!(
        matches!(
            db.begin_replacement(file.id, "/q", arr, "episode", &[31], false, at + 1)
                .await
                .expect("begin"),
            Admission::Capped { .. }
        ),
        "no grant is left, the attempt is closed, and its charge counts"
    );
    db.delete_item(file.id).await.expect("delete");
}

/// A request the Arr accepts closes the attempts it replaced; an import recorded before
/// the wait it ends still links it; a file reports to a predecessor once per successor; a
/// search limit stops an admission before it charges anything; and a check's verdict is
/// kept with its result.
pub(super) async fn takeovers_and_late_records(db: &Db) {
    use infinidysk_db::replacements::{Admission, REPLACEMENT_LIMIT};
    let arr = uuid::Uuid::now_v7();
    let at = 2_000;
    let begin = |item: ItemId, ids: &'static [i64], search: bool, at: i64| {
        db.begin_replacement(item, "/t", arr, "episode", ids, search, at)
    };

    // The user's grant took over from an unfinished attempt; the request it paid for
    // closes that attempt too, so a later automatic repair cannot continue its charge.
    let file = requested_file(db, "takeover.mkv", arr, at).await;
    assert!(
        db.grant_replacement(file.id, &file.path, at)
            .await
            .expect("grant")
    );
    let Admission::Allowed {
        attempt: taken,
        granted: true,
        ..
    } = begin(file.id, &[31], false, at + 1).await.expect("begin")
    else {
        panic!("the grant pays");
    };
    let (_, status) = db.health(file.id).await.expect("query").expect("file");
    let hidden = HealthStatus {
        state: HealthState::Hidden,
        ..status
    };
    let replaced = Finish {
        replaced: Some((taken, at + 1)),
        ..Finish::default()
    };
    assert!(
        db.finish_health(file.id, &hidden, Recheck::None, Recheck::None, replaced)
            .await
            .expect("hide")
    );
    assert_eq!(
        db.hiding_replacement(file.id, arr, at + 1)
            .await
            .expect("query"),
        Some(taken)
    );
    assert!(
        matches!(
            begin(file.id, &[31], false, at + 2).await.expect("begin"),
            Admission::Capped { .. }
        ),
        "the attempt the request replaced is closed, and its charge counts"
    );
    db.delete_item(file.id).await.expect("delete");

    // A request that replaced an attempt still waiting for the Arr's grab ends that wait:
    // the Arr's next download is the request's, so the closed attempt is not given it.
    let other = uuid::Uuid::now_v7();
    let file = requested_file(db, "superseded.mkv", other, at).await;
    let open = db
        .resume_replacement(file.id, other, "episode", &[31], None, at)
        .await
        .expect("resume")
        .expect("the file's attempt");
    let Admission::Allowed {
        attempt: waiting, ..
    } = db
        .begin_waiting_replacement(file.id, &file.path, other, "season", &[1], at)
        .await
        .expect("begin")
    else {
        panic!("the season has room");
    };
    assert_eq!(
        db.waiting_replacement(file.id, other).await.expect("query"),
        Some(waiting)
    );
    let (_, status) = db.health(file.id).await.expect("query").expect("file");
    let hidden = HealthStatus {
        state: HealthState::Hidden,
        ..status
    };
    let replaced = Finish {
        replaced: Some((open, at + 1)),
        ..Finish::default()
    };
    assert!(
        db.finish_health(file.id, &hidden, Recheck::None, Recheck::None, replaced)
            .await
            .expect("hide")
    );
    assert_eq!(
        db.waiting_replacement(file.id, other).await.expect("query"),
        None,
        "the closed attempt no longer waits"
    );
    db.delete_item(file.id).await.expect("delete");

    // The import of the download the Arr queued arrives before the wait is recorded.
    let early = ItemId::new();
    let link = |ids: &'static [i64], successor, imported_at, download| {
        db.link_replacement(arr, "episode", ids, successor, imported_at, download)
    };
    assert_eq!(
        link(&[32], early, at + 10, "Download-1")
            .await
            .expect("link"),
        []
    );
    let waiting = db
        .track_replacement(
            ItemId::new(),
            "/w",
            arr,
            "episode",
            &[32],
            Some("download-1"),
            at + 11,
        )
        .await
        .expect("track");
    assert_eq!(
        db.replacement_successor(waiting).await.expect("query"),
        Some(early)
    );
    // With several downloads queued, a file created after the wait started.
    let later = ItemId::new();
    link(&[33], later, at + 13, "d").await.expect("link");
    let timed = db
        .track_replacement(ItemId::new(), "/t", arr, "episode", &[33], None, at + 12)
        .await
        .expect("track");
    assert_eq!(
        db.replacement_successor(timed).await.expect("query"),
        Some(later)
    );
    // An unfinished attempt resumed to wait for a download already imported.
    let resumed = ItemId::new();
    let unfinished = begin(resumed, &[34], false, at + 14).await.expect("begin");
    let imported = ItemId::new();
    assert_eq!(
        link(&[34], imported, at + 13, "dl-2").await.expect("link"),
        []
    );
    let resumed = db
        .resume_replacement(resumed, arr, "episode", &[34], Some("DL-2"), at + 15)
        .await
        .expect("resume");
    assert!(matches!(unfinished, Admission::Allowed { attempt, .. } if Some(attempt) == resumed));
    assert_eq!(
        db.replacement_successor(resumed.expect("resumed"))
            .await
            .expect("query"),
        Some(imported)
    );

    // A second attempt linked to the same successor reports nothing again.
    let pair = ItemId::new();
    let successor = ItemId::new();
    begin(pair, &[35], false, at + 20).await.expect("begin");
    assert_eq!(
        link(&[35], successor, at + 21, "d5")
            .await
            .expect("link")
            .len(),
        1
    );
    let report = || {
        db.report_replacement(
            successor,
            HealthResult::Healthy,
            |_| "passed".to_owned(),
            at + 22,
        )
    };
    assert_eq!(report().await.expect("report"), 1);
    let again = db
        .track_replacement(pair, "/p", arr, "episode", &[35], Some("d5"), at + 23)
        .await
        .expect("track");
    assert_eq!(
        db.replacement_successor(again).await.expect("query"),
        Some(successor)
    );
    assert_eq!(
        link(&[35], successor, at + 21, "d5").await.expect("link"),
        []
    );
    assert_eq!(report().await.expect("report"), 0);
    assert_eq!(db.item_checks(pair, 5).await.expect("query").len(), 1);

    // At the search limit, an admission charges nothing and leaves a grant unused.
    for _ in 0..infinidysk_db::SEARCH_LIMIT {
        assert!(
            db.reserve_searches(arr, "episode", &[36], at + 30)
                .await
                .expect("reserve")
        );
    }
    let granted = ItemId::new();
    assert!(
        db.grant_replacement(granted, "/g", at + 30)
            .await
            .expect("grant")
    );
    for item in [ItemId::new(), granted] {
        assert_eq!(
            begin(item, &[36], true, at + 30).await.expect("begin"),
            Admission::SearchLimited
        );
    }
    assert!(
        !db.grant_replacement(granted, "/g", at + 30)
            .await
            .expect("grant"),
        "the grant is still unused"
    );
    for _ in 0..REPLACEMENT_LIMIT {
        assert!(matches!(
            begin(ItemId::new(), &[36], false, at + 31)
                .await
                .expect("begin"),
            Admission::Allowed { .. }
        ));
    }

    // A check's verdict is kept with its result, and not when a request superseded it.
    let file = requested_file(db, "verdict.mkv", uuid::Uuid::now_v7(), at).await;
    let (_, read) = db.health(file.id).await.expect("query").expect("file");
    let healthy = HealthStatus {
        state: HealthState::Healthy,
        ..read
    };
    let finish = |result| Finish {
        verdict: Some(CheckVerdict {
            result,
            message: |_, _| String::new(),
        }),
        ends_repair: true,
        ..Finish::default()
    };
    assert!(db.request_repair(file.id, at).await.expect("request"));
    let stale = db
        .finish_health(
            file.id,
            &healthy,
            Recheck::None,
            Recheck::None,
            finish(HealthResult::Damaged),
        )
        .await
        .expect("finish");
    assert!(!stale);
    assert_eq!(db.replacement_result(file.id).await.expect("query"), None);
    let (_, current) = db.health(file.id).await.expect("query").expect("file");
    let healthy = HealthStatus {
        state: HealthState::Healthy,
        ..current
    };
    assert!(
        db.finish_health(
            file.id,
            &healthy,
            Recheck::None,
            Recheck::None,
            finish(HealthResult::Healthy),
        )
        .await
        .expect("finish")
    );
    assert_eq!(
        db.replacement_result(file.id).await.expect("query"),
        Some(HealthResult::Healthy)
    );
    db.delete_item(file.id).await.expect("delete");
}

pub(super) async fn replacement_charges(db: &Db) {
    use infinidysk_db::replacements::{Admission, REPLACEMENT_WINDOW_MS};
    const W: i64 = REPLACEMENT_WINDOW_MS;
    const DAY: i64 = 86_400_000;
    deferred_admission(db).await;
    let arr = uuid::Uuid::now_v7();
    let begin = |item: ItemId, ids: &'static [i64], at: i64| {
        db.begin_replacement(item, "/content/y.mkv", arr, "episode", ids, false, at)
    };
    let charge = |attempt, item: ItemId, ids: &'static [i64], at: i64| {
        db.charge_replacement(
            attempt,
            item,
            "/content/y.mkv",
            arr,
            "episode",
            ids,
            false,
            at,
        )
    };
    let allowed = |admission| match admission {
        Admission::Allowed { attempt, .. } => attempt,
        other => panic!("{other:?}"),
    };
    let fill = |id: &'static [i64], times: usize, at: i64| async move {
        for _ in 0..times {
            let attempt = allowed(begin(ItemId::new(), id, at).await.expect("begin"));
            db.requested_replacement(attempt, at).await.expect("update");
        }
    };

    // Episode 6 joins an attempt started on day 0 on day 13 and counts from day 13.
    let first = ItemId::new();
    let attempt = allowed(begin(first, &[5], 0).await.expect("begin"));
    assert_eq!(
        begin(first, &[5, 6], 13 * DAY).await.expect("begin"),
        Admission::Allowed {
            attempt,
            new: false,
            granted: false,
            reservation: None,
        }
    );
    db.requested_replacement(attempt, 13 * DAY)
        .await
        .expect("update");
    fill(&[6], 2, 13 * DAY).await;
    db.prune_replacements(15 * DAY - W).await.expect("prune");
    assert_eq!(
        begin(ItemId::new(), &[6], 15 * DAY).await.expect("begin"),
        Admission::Capped {
            until: 13 * DAY + W
        },
        "episode 6 counts from when it joined"
    );

    // Continuing a finished attempt checks the media it newly covers.
    let hidden = ItemId::new();
    let hid = allowed(begin(hidden, &[7], 15 * DAY).await.expect("begin"));
    db.requested_replacement(hid, 15 * DAY)
        .await
        .expect("update");
    assert!(matches!(
        charge(hid, hidden, &[7, 6], 15 * DAY + 1)
            .await
            .expect("charge"),
        Admission::Capped { .. }
    ));
    fill(&[7], 2, 15 * DAY).await;
    assert!(
        matches!(
            begin(ItemId::new(), &[7], 15 * DAY + 3)
                .await
                .expect("begin"),
            Admission::Capped { .. }
        ),
        "episode 7 stays charged"
    );

    // Tracking a replacement the Arr queued charges nothing; the file from that download
    // replaces the tracked one although it arrived first, a file from another does not.
    let queued = ItemId::new();
    let track = || {
        db.track_replacement(
            queued,
            "/q",
            arr,
            "episode",
            &[9],
            Some("Queued-1"),
            16 * DAY,
        )
    };
    let tracked = track().await.expect("track");
    assert_eq!(track().await.expect("track"), tracked, "tracked once");
    fill(&[9], 3, 16 * DAY).await;
    let link =
        |download| db.link_replacement(arr, "episode", &[9], ItemId::new(), 16 * DAY - 1, download);
    assert_eq!(link("other").await.expect("link"), []);
    let linked = link("queued-1").await.expect("link");
    assert_eq!(linked.iter().map(|r| r.item).collect::<Vec<_>>(), [queued]);

    // A queued download the Arr found later does not inherit the charge of the request
    // before it: it is tracked apart, and the delete after it fails needs room.
    let spent = ItemId::new();
    let paid = allowed(begin(spent, &[20], 17 * DAY).await.expect("begin"));
    db.requested_replacement(paid, 17 * DAY)
        .await
        .expect("update");
    fill(&[20], 2, 17 * DAY).await;
    let track_spent = |download| {
        db.track_replacement(
            spent,
            "/s",
            arr,
            "episode",
            &[20],
            Some(download),
            17 * DAY + 1,
        )
    };
    let other = track_spent("d2").await.expect("track");
    assert_ne!(other, paid);
    assert_eq!(
        track_spent("D2").await.expect("track"),
        other,
        "the same wait"
    );
    assert_ne!(
        track_spent("d3").await.expect("track"),
        other,
        "another download"
    );
    let fallback = || charge(other, spent, &[20], 17 * DAY + 2);
    assert!(matches!(
        fallback().await.expect("charge"),
        Admission::Capped { .. }
    ));
    // The user's unused grant admits that first destructive call.
    assert!(
        db.grant_replacement(spent, "/s", 17 * DAY + 2)
            .await
            .expect("grant")
    );
    assert!(matches!(
        fallback().await.expect("charge"),
        Admission::Allowed { granted: true, .. }
    ));
    // A continued attempt that was pruned meanwhile is started again as a new request:
    // refused at the limit, and paid for by the user's unused grant.
    let pruned = ItemId::new();
    let gone = uuid::Uuid::now_v7();
    let restart = || charge(gone, pruned, &[20], 17 * DAY + 3);
    assert!(matches!(
        restart().await.expect("charge"),
        Admission::Capped { .. }
    ));
    assert!(
        db.grant_replacement(pruned, "/p", 17 * DAY + 3)
            .await
            .expect("grant")
    );
    assert!(
        matches!(
            restart().await.expect("charge"),
            Admission::Allowed { granted: true, .. }
        ),
        "the grant pays for an attempt that was pruned"
    );
    assert!(
        db.grant_replacement(pruned, "/p", 17 * DAY + 4)
            .await
            .expect("grant"),
        "the grant was used up"
    );
    // An attempt that has its successor is not continued either. That file vouches for
    // the media the attempt covered when linked, so a delete that also covers episode
    // 141 is a new attempt.
    let done = ItemId::new();
    let linked = allowed(begin(done, &[140], 19 * DAY).await.expect("begin"));
    db.requested_replacement(linked, 19 * DAY)
        .await
        .expect("update");
    db.link_replacement(arr, "episode", &[140], ItemId::new(), 19 * DAY + 1, "d")
        .await
        .expect("link");
    assert!(db.replacement_linked(done).await.expect("query"));
    let Admission::Allowed {
        attempt: next,
        new: true,
        ..
    } = charge(linked, done, &[140, 141], 19 * DAY + 2)
        .await
        .expect("charge")
    else {
        panic!("a linked attempt is not continued");
    };
    assert_ne!(next, linked);

    // An attempt that awaits a known download is linked only by a file from it.
    let awaiting = ItemId::new();
    db.track_replacement(
        awaiting,
        "/a",
        arr,
        "episode",
        &[21],
        Some("want"),
        18 * DAY,
    )
    .await
    .expect("track");
    let link = |download| {
        db.link_replacement(arr, "episode", &[21], ItemId::new(), 18 * DAY + 1, download)
    };
    assert_eq!(link("unrelated").await.expect("link"), []);
    let linked = link("want").await.expect("link");
    assert_eq!(
        linked.iter().map(|r| r.item).collect::<Vec<_>>(),
        [awaiting]
    );

    // The user's grant belongs to the repair they asked for: the fallback it pays for
    // uses it up even with room, so a later automatic repair finds the limit.
    let asked = ItemId::new();
    let grant = |at| db.grant_replacement(asked, "/u", at);
    assert!(grant(19 * DAY).await.expect("grant"));
    let waited = db
        .track_replacement(asked, "/u", arr, "episode", &[23], Some("d"), 19 * DAY)
        .await
        .expect("track");
    let fallback = |at| charge(waited, asked, &[23], at);
    assert!(matches!(
        fallback(19 * DAY + 1).await.expect("charge"),
        Admission::Allowed { attempt, granted: true, .. } if attempt == waited
    ));
    db.requested_replacement(waited, 19 * DAY + 1)
        .await
        .expect("update");
    fill(&[23], 2, 19 * DAY + 2).await;
    assert!(
        matches!(
            begin(asked, &[23], 19 * DAY + 3).await.expect("begin"),
            Admission::Capped { .. }
        ),
        "the grant was used"
    );

    // At the limit, a granted fallback whose Arr call ended unclearly is retried on the
    // same charge.
    let unclear = ItemId::new();
    fill(&[24], 3, 19 * DAY).await;
    assert!(
        db.grant_replacement(unclear, "/c", 19 * DAY)
            .await
            .expect("grant")
    );
    let tracked = db
        .track_replacement(unclear, "/c", arr, "episode", &[24], Some("want"), 19 * DAY)
        .await
        .expect("track");
    let fallback = |at| charge(tracked, unclear, &[24], at);
    assert!(matches!(
        fallback(19 * DAY + 1).await.expect("charge"),
        Admission::Allowed { granted: true, .. }
    ));
    assert!(matches!(
        fallback(19 * DAY + 2).await.expect("charge"),
        Admission::Allowed { attempt, granted: false, .. } if attempt == tracked
    ));

    // A fallback search's successor is a file created from when it started, stored
    // before its call: one created during the wait before it does not claim the file,
    // and one an import delivers while the call is in flight does.
    let fell_back = ItemId::new();
    let waiting = db
        .track_replacement(
            fell_back,
            "/f",
            arr,
            "episode",
            &[25],
            Some("failed"),
            20 * DAY,
        )
        .await
        .expect("track");
    allowed(
        charge(waiting, fell_back, &[25], 20 * DAY + 10)
            .await
            .expect("charge"),
    );
    db.start_fallback(waiting, 20 * DAY + 10)
        .await
        .expect("start");
    let during_wait = db
        .link_replacement(
            arr,
            "episode",
            &[25],
            ItemId::new(),
            20 * DAY + 5,
            "unrelated",
        )
        .await
        .expect("link");
    assert!(
        !during_wait.iter().any(|r| r.item == fell_back),
        "{during_wait:?}"
    );
    let in_flight = db
        .link_replacement(
            arr,
            "episode",
            &[25],
            ItemId::new(),
            20 * DAY + 11,
            "fallback",
        )
        .await
        .expect("link");
    assert_eq!(
        in_flight.iter().map(|r| r.item).collect::<Vec<_>>(),
        [fell_back]
    );

    // A fallback search started near the end of its wait's window links a successor
    // created after that window: the window counts from the search.
    let late = ItemId::new();
    let late_wait = db
        .track_replacement(late, "/l", arr, "episode", &[26], Some("late"), 21 * DAY)
        .await
        .expect("track");
    let searched = 21 * DAY + W - 10;
    allowed(
        charge(late_wait, late, &[26], searched)
            .await
            .expect("charge"),
    );
    db.start_fallback(late_wait, searched).await.expect("start");
    let after_window = db
        .link_replacement(arr, "episode", &[26], ItemId::new(), 21 * DAY + W + 5, "f")
        .await
        .expect("link");
    assert_eq!(
        after_window.iter().map(|r| r.item).collect::<Vec<_>>(),
        [late]
    );

    // The first conclusive check of a recent file is kept.
    let content = db
        .item(ItemId::CONTENT)
        .await
        .expect("query")
        .expect("seeded");
    let file = Item::child(&content, "kept.mkv", ItemKind::Directory).expect("valid");
    db.insert(std::slice::from_ref(&file), &[])
        .await
        .expect("insert");
    let report =
        |result| db.report_replacement(file.id, result, |_| "checked".to_owned(), file.created_at);
    report(HealthResult::Damaged).await.expect("report");
    report(HealthResult::Healthy).await.expect("report");
    assert_eq!(
        db.replacement_result(file.id).await.expect("query"),
        Some(HealthResult::Damaged)
    );
    // A file linked after its first check reports that check, whatever a later one says.
    let replaced = ItemId::new();
    let at = file.created_at - 1;
    let attempt = db
        .begin_replacement(replaced, "/r", arr, "episode", &[22], false, at)
        .await
        .expect("begin");
    db.requested_replacement(allowed(attempt), at)
        .await
        .expect("update");
    db.link_replacement(arr, "episode", &[22], file.id, file.created_at, "job")
        .await
        .expect("link");
    let written = db
        .report_replacement(
            file.id,
            HealthResult::Healthy,
            |r| format!("{r:?}"),
            file.created_at,
        )
        .await
        .expect("report");
    assert_eq!(written, 1);
    let rows = db.item_checks(replaced, 5).await.expect("query");
    assert_eq!(
        (rows[0].result, rows[0].message.as_deref()),
        (HealthResult::Damaged, Some("Damaged"))
    );
    db.prune_replacements(i64::MAX).await.expect("prune");
    assert_eq!(db.replacement_result(file.id).await.expect("query"), None);
    db.delete_item(file.id).await.expect("delete");
}

/// The first check passes. A reader returns while the transaction is
/// reserving the search, before any Arr call has been dispatched.
async fn deferred_admission(db: &Db) {
    use infinidysk_db::replacements::{Admission, RepairStep};
    let now = infinidysk_db::now_ms();
    let arr = uuid::Uuid::now_v7();
    let file = requested_file(db, "held.mkv", arr, now).await;
    assert!(db.request_repair(file.id, now).await.expect("grant"));
    for step in [
        RepairStep::Wait,
        RepairStep::Fallback(None),
        RepairStep::Search(uuid::Uuid::now_v7()),
    ] {
        let checked = std::cell::Cell::new(false);
        let result = db
            .admit_repair(&file, arr, "episode", &[31], step, || {
                checked.replace(true).then_some(123)
            })
            .await
            .expect("admission");
        assert_eq!(result, Admission::Deferred { until: 123 });
        assert!(
            db.health(file.id)
                .await
                .expect("read")
                .expect("file")
                .1
                .manual_repair
        );
        assert_eq!(
            db.pending_fallback(file.id, arr).await.expect("fallback"),
            None
        );
        assert_eq!(
            db.waiting_replacement(file.id, arr).await.expect("wait"),
            None
        );
    }
    // A paused blocklist gives back every slot in its pack. A search by
    // another caller and the resumed search must each keep their own slots.
    let ids = &[31, 32];
    let admit = |step| db.admit_repair(&file, arr, "episode", ids, step, || None);
    let Admission::Allowed {
        attempt,
        reservation: Some(held),
        ..
    } = admit(RepairStep::Wait).await.expect("wait")
    else {
        panic!("the wait has room");
    };
    assert_eq!(
        db.waiting_replacement(file.id, arr)
            .await
            .expect("waiting attempt"),
        Some(attempt)
    );
    assert!(
        db.reserve_searches(arr, "episode", ids, now)
            .await
            .expect("other search")
    );
    db.release_unsent_search(held).await.expect("release wait");
    // The grab has disappeared from history. A direct search must end the
    // abandoned wait so the file it brings can report its health.
    let Admission::Allowed {
        attempt: continued, ..
    } = admit(RepairStep::Replace(None)).await.expect("resume")
    else {
        panic!("the same attempt has room");
    };
    assert_eq!(continued, attempt);
    assert_eq!(
        db.waiting_replacement(file.id, arr)
            .await
            .expect("ended wait"),
        None
    );
    db.release_unsent_search(held)
        .await
        .expect("already released");
    for &id in ids {
        assert!(
            db.reserve_searches(arr, "episode", &[id], now)
                .await
                .expect("last slot")
        );
        assert!(
            !db.reserve_searches(arr, "episode", &[id], now)
                .await
                .expect("limit")
        );
    }
    let imported = ItemId::new();
    db.link_replacement(
        arr,
        "episode",
        ids,
        imported,
        infinidysk_db::now_ms() + 1,
        "new",
    )
    .await
    .expect("import");
    assert_eq!(
        db.replacement_successor(attempt)
            .await
            .expect("linked file"),
        Some(imported)
    );
    db.delete_item(file.id).await.expect("delete");
}
