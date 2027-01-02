//! What is accepted, what is refused, and what a job does until its files are there.

use infinidysk_db::torrents::{AccountState, TorrentList, TorrentQuery};
use infinidysk_debrid::{Remote, RemoteFile, RemoteState, Suspension};
use infinidysk_testkit::debrid::{ApiFault, Call, Shape, Stage, When};

use super::*;

/// Downloads at once, for the size of these packs.
const FAST: Supply = Supply::Download { rate: 50_000_000 };

fn strict(pack: &Pack) -> NewTorrent<'_> {
    NewTorrent {
        downloads: Some(false),
        ..grab(pack)
    }
}

/// The reason of a refusal, after checking that only the history keeps it.
async fn refused(rig: &Rig, result: Result<Submitted, SubmitError>) -> String {
    let SubmitError::Refused { job, reason } = result.unwrap_err() else {
        panic!("not refused with a job")
    };
    let stored = rig.job(job).await;
    assert_eq!(stored.state, TorrentState::Failed);
    assert_eq!(stored.last_error.as_deref(), Some(reason.as_str()));
    assert!(!stored.client_visible && stored.history_visible);
    assert_eq!(stored.intent, None, "nothing is left open");
    reason
}

#[tokio::test(flavor = "multi_thread")]
async fn a_miss_is_refused_at_once_and_never_starts_a_download() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let (missing, running) = (season("Pack"), season("Other Pack"));
        rig.hold(&missing, FAST);
        rig.hold(&running, FAST);
        // The user is downloading this one. It is not ours to wait for.
        rig.fake.users_item(&running, Stage::Downloading);
        for pack in [&missing, &running] {
            let reason = refused(&rig, torrents.submit(strict(pack)).await).await;
            assert!(reason.contains("may not start downloads"), "{reason}");
        }
        assert_eq!(rig.fake.downloads_started(), [] as [&str; 0]);
        assert!(rig.fake.created().is_empty() && rig.fake.touched().is_empty());

        // The client can take the next release, also the same one with permission.
        let job = torrents.submit(grab(&missing)).await.unwrap().job;
        let job = torrents.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed);
        rig.database.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_policy_refuses_before_anything_is_sent() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        for (new, why) in [
            (
                NewTorrent {
                    account: None,
                    ..grab(&pack)
                },
                "No debrid account is chosen",
            ),
            (
                NewTorrent {
                    downloads: None,
                    ..grab(&pack)
                },
                "Choose in the settings",
            ),
            (
                NewTorrent {
                    account: Some(OTHER),
                    ..grab(&pack)
                },
                "is not in the settings",
            ),
            (
                NewTorrent {
                    selection: Some(&[90]),
                    ..grab(&pack)
                },
                "not in this torrent",
            ),
        ] {
            let reason = refused(&rig, torrents.submit(new).await).await;
            assert!(reason.contains(why), "{reason}");
        }
        // Only a torrent file tells which files these are.
        let (link, new) = (pack.magnet(), grab(&pack));
        let chosen = NewTorrent {
            input: Input::Magnet(&link),
            selection: Some(&[0]),
            ..new
        };
        let reason = refused(&rig, torrents.submit(chosen).await).await;
        assert!(
            reason.contains("Add it instead of a magnet link"),
            "{reason}"
        );
        let archives = Pack::builder("Archives")
            .file("a.rar", 9)
            .file("a.r00", 9)
            .build();
        let reason = refused(&rig, torrents.submit(grab(&archives)).await).await;
        assert!(reason.contains("in archives"), "{reason}");

        let account = torrents.accounts.get(ACCOUNT).unwrap();
        account.suspend(Suspension::Plan);
        let reason = refused(&rig, torrents.submit(grab(&pack)).await).await;
        assert!(reason.contains("plan"), "{reason}");
        account.resume();

        for input in [Input::Magnet("http://t.example/a"), Input::File(b"d4:spam")] {
            let result = torrents
                .submit(NewTorrent {
                    input,
                    ..grab(&pack)
                })
                .await;
            assert!(matches!(result, Err(SubmitError::Invalid(_))), "{result:?}");
        }
        assert!(rig.fake.log().is_empty(), "{:?}", rig.fake.log());
        rig.database.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_same_torrent_is_one_job_until_it_is_removed() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let first = torrents.submit(grab(&pack)).await.unwrap();
        assert!(!first.existing);
        let again = torrents.submit(grab(&pack)).await.unwrap();
        assert!(again.existing);
        assert_eq!(again.job.id, first.job.id);
        let other = NewTorrent {
            selection: Some(&[0]),
            ..grab(&pack)
        };
        let conflict = torrents.submit(other).await;
        assert!(
            matches!(conflict, Err(SubmitError::Conflict(_))),
            "{conflict:?}"
        );

        // Two clients own separate jobs, and share what is at the service.
        let two = NewTorrent {
            client: Some(OTHER),
            ..grab(&pack)
        };
        let two = torrents.submit(two).await.unwrap().job;
        assert_ne!(two.id, first.job.id);
        let (one, two) = tokio::join!(
            torrents.finish_job(first.job.id),
            torrents.finish_job(two.id)
        );
        assert_eq!(
            (one.state, two.state),
            (TorrentState::Completed, TorrentState::Completed)
        );
        assert_eq!(rig.fake.items().len(), 1, "one remote item");
        let folders = rig.tree().await;
        assert!(folders.contains(&"tv/Pack/".into()) && folders.contains(&"tv/Pack (2)/".into()));

        torrents.detach(SONARR, &[one.id]).await.unwrap();
        let next = torrents.submit(grab(&pack)).await.unwrap();
        assert!(!next.existing && next.job.generation > one.generation);
        rig.database.close().await;
    }
}

/// Real-Debrid makes a new item for every add. Ours must be told apart from the user's.
#[tokio::test(flavor = "multi_thread")]
async fn an_unselected_item_of_the_user_stays_as_it_is() {
    for lost in [None, Some(Call::Add), Some(Call::Select)] {
        for rig in Rig::each(Options::real_debrid).await {
            let pack = season("Pack");
            rig.hold(&pack, FAST);
            let theirs = rig.fake.users_item(&pack, Stage::WaitingForSelection);
            if let Some(call) = lost {
                rig.fake.fault(call, When::Once, ApiFault::LostReply);
            }
            let torrents = rig.boot();
            let job = torrents.submit(grab(&pack)).await.unwrap().job;
            let job = torrents.finish_job(job.id).await;
            assert_eq!(job.state, TorrentState::Completed, "{lost:?}: {job:?}");
            assert_ne!(job.remote_id, Some(theirs));
            assert!(rig.fake.touched().is_empty(), "{lost:?}");
            assert_eq!(rig.fake.created().len(), 1, "{lost:?}");
            rig.database.close().await;
        }
    }
}

/// An item that is there with enough selected is used, and one with less is not changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_selected_item_of_the_user_is_used_when_it_fits() {
    for (selected, fits) in [(&[0, 1][..], true), (&[0], false), (&[0, 1, 2], false)] {
        for rig in Rig::each(Options::real_debrid).await {
            let pack = season("Pack");
            rig.hold(&pack, FAST);
            rig.fake.users_item_with(&pack, Stage::Ready, selected);
            let torrents = rig.boot();
            if !fits {
                let reason = refused(&rig, torrents.submit(strict(&pack)).await).await;
                assert!(reason.contains("other files selected"), "{reason}");
            }
            let result = torrents.submit(grab(&pack)).await;
            if fits {
                let job = torrents.finish_job(result.unwrap().job.id).await;
                assert_eq!(job.state, TorrentState::Completed);
            } else {
                let reason = refused(&rig, result).await;
                assert!(reason.contains("other files selected"), "{reason}");
            }
            assert!(rig.fake.created().is_empty() && rig.fake.touched().is_empty());
            rig.database.close().await;
        }
    }
}

/// Once the Arr was told yes, it has to see what became of the torrent.
#[tokio::test(flavor = "multi_thread")]
async fn a_refusal_after_the_answer_stays_visible() {
    for rig in Rig::each(Options::torbox).await {
        let mut torrents = rig.boot();
        Arc::get_mut(&mut torrents).unwrap().timing.answer = Duration::from_millis(150);
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        torrents.crash.arm(Point::AddAnswered);
        let submitted = torrents.submit(strict(&pack)).await.unwrap();
        assert_eq!(
            submitted.job.state,
            TorrentState::Adding,
            "the outcome is unknown"
        );
        torrents.crash.go_on.notify_one();
        let started = Instant::now();
        let job = loop {
            let job = rig.job(submitted.job.id).await;
            if !job.state.is_active() {
                break job;
            }
            assert!(started.elapsed() < Duration::from_secs(10));
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(job.state, TorrentState::Failed);
        assert!(job.client_visible, "the client was told yes");
        rig.database.close().await;
    }
}

/// The client sends a torrent again before the service answered the first time. Told yes at
/// once, it would wait for a job that is refused a moment later.
#[tokio::test(flavor = "multi_thread")]
async fn a_second_submission_gets_the_answer_of_the_first() {
    for (allowed, kept) in [(false, false), (true, true)] {
        for rig in Rig::each(Options::torbox).await {
            let torrents = rig.boot();
            let pack = season("Pack");
            rig.hold(&pack, FAST);
            torrents.crash.arm(Point::AddAnswered);
            let submit = || {
                let (torrents, pack) = (Arc::clone(&torrents), pack.clone());
                tokio::spawn(async move {
                    let downloads = Some(allowed);
                    let new = NewTorrent {
                        downloads,
                        ..grab(&pack)
                    };
                    torrents.submit(new).await
                })
            };
            let first = submit();
            torrents.crash.reached().await;
            let second = submit();
            tokio::time::sleep(Duration::from_millis(200)).await;
            assert!(!second.is_finished(), "nobody knows the answer yet");
            torrents.crash.go_on.notify_one();
            let (first, second) = (first.await.unwrap(), second.await.unwrap());
            if kept {
                let (first, second) = (first.unwrap(), second.unwrap());
                assert_eq!(first.job.id, second.job.id);
                assert!(!first.existing && second.existing);
            } else {
                let why = refused(&rig, first).await;
                assert_eq!(refused(&rig, second).await, why);
            }
            rig.database.close().await;
        }
    }
}

/// The client hung up during its first submission and sends the torrent again. While the job
/// is taken back, nobody is told yes about it.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_is_taken_back_is_submitted_anew() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let first = torrents.submit(grab(&pack)).await.unwrap();
        // Something else is being published.
        let publishing = torrents.queue.hold_publishing().await;
        let taken_back = tokio::spawn({
            let (torrents, first) = (Arc::clone(&torrents), first.clone());
            async move { torrents.take_back(SONARR, &first).await }
        });
        let begun = tokio::time::timeout(Duration::from_secs(5), async {
            while torrents.submissions()[&first.job.id].try_lock().is_ok() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        begun.await.expect("it waits for its turn to publish");
        let second = tokio::spawn({
            let (torrents, pack) = (Arc::clone(&torrents), pack.clone());
            async move { torrents.submit(grab(&pack)).await }
        });
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert!(!second.is_finished(), "the first job is still there");
        drop(publishing);
        assert!(taken_back.await.unwrap().unwrap());
        let second = second.await.unwrap().unwrap();
        assert!(!second.existing && second.job.id != first.job.id);
        let job = torrents.finish_job(second.job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert!(job.client_visible);
        rig.database.close().await;
    }
}

/// Notifications tell about torrents as about NZBs, but not about refused ones. A retry has a
/// result of its own, and each is told once by its id.
#[tokio::test(flavor = "multi_thread")]
async fn accepted_torrents_are_reported_when_they_end() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let (pack, lost) = (season("Pack"), season("Other Pack"));
        rig.hold(&pack, FAST);
        rig.hold(&lost, FAST);
        refused(&rig, torrents.submit(strict(&pack)).await).await;
        assert_eq!(*rig.reports.lock().unwrap(), [], "the client was told");

        let good = torrents.submit(grab(&pack)).await.unwrap().job.id;
        let done = torrents.finish_job(good).await;
        let link = format!("magnet:?xt=urn:btih:{}", lost.hash());
        let nameless = NewTorrent {
            input: Input::Magnet(&link),
            ..grab(&lost)
        };
        let bad = torrents.store(nameless).await;
        assert_eq!(bad.name, lost.hash());
        let stop = Stop::End("What the service said.".to_owned());
        torrents.stopped(&bad, stop, None).await;
        let stop = Stop::End("It ended already.".to_owned());
        torrents.stopped(&bad, stop, None).await;
        let counted = Stats {
            completed: 1,
            failed: 1,
            bytes: done.total_bytes,
        };
        assert_eq!(torrents.stats(), counted, "a refusal is no failure");
        let torrents = rig.boot();
        torrents.retry(bad.id).await.unwrap().unwrap();
        torrents.finish_job(bad.id).await;
        let reports = rig.reports.lock().unwrap().clone();
        let why = "The torrent failed. Its details in Queue say why.";
        let told: Vec<_> = reports.iter().map(|r| (r.1.as_str(), r.2)).collect();
        assert_eq!(
            told,
            [
                ("Pack", Ok(3)),
                ("Unnamed import", Err(why)),
                ("Other Pack", Ok(3))
            ]
        );
        let ids: std::collections::HashSet<_> = reports.iter().map(|r| r.0).collect();
        assert_eq!(ids.len(), 3);
        rig.database.close().await;
    }
}

/// The add was sent, and the client removed the job before the answer came.
#[tokio::test(flavor = "multi_thread")]
async fn an_add_without_an_owner_is_found_for_the_next_job() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let id = torrents.store(grab(&pack)).await.id;
        torrents.crash.arm(Point::AddAnswered);
        let worker = tokio::spawn({
            let torrents = Arc::clone(&torrents);
            async move { torrents.finish_job(id).await }
        });
        torrents.crash.reached().await;
        torrents.detach(SONARR, &[id]).await.unwrap();
        // The step ends where it is. What was sent stays recorded, and is looked for.
        let job = worker.await.unwrap();
        assert_eq!(job.state, TorrentState::Cancelled);
        assert!(job.intent.is_some() && job.remote_id.is_none(), "{job:?}");
        torrents.settle_all().await;
        let job = rig.job(id).await;
        let made = job.remote_id.expect("the search found the item");
        assert_eq!(rig.fake.created(), std::slice::from_ref(&made));

        // The next job uses that item, also when nothing is selected in it yet.
        let next = torrents.submit(grab(&pack)).await.unwrap().job;
        let next = torrents.finish_job(next.id).await;
        assert_eq!(
            (next.state, next.remote_id),
            (TorrentState::Completed, Some(made))
        );
        rig.database.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_stands_still_fails_but_a_pause_does_not_count() {
    for rig in Rig::all().await {
        let mut torrents = rig.boot();
        Arc::get_mut(&mut torrents).unwrap().timing.stall = Duration::from_millis(600);
        let pack = season("Pack");
        rig.hold(
            &pack,
            Supply::Stalls {
                rate: 50_000_000,
                at: 400_000,
            },
        );
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        assert_eq!(torrents.pause(&[id], true).await.unwrap(), 1);
        tokio::time::sleep(Duration::from_millis(700)).await;
        torrents.drive(rig.job(id).await, None, None).await;
        assert!(rig.job(id).await.state.is_active(), "it is held");
        torrents.pause(&[id], false).await.unwrap();
        torrents.drive(rig.job(id).await, None, None).await;
        let job = rig.job(id).await;
        assert!(job.state.is_active(), "its clock starts anew: {job:?}");

        let job = torrents.finish_job(id).await;
        let reason = job.last_error.unwrap();
        assert!(reason.contains("no progress"), "{reason}");
        assert!(job.done_bytes > 0 && job.client_visible);
        rig.database.close().await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_pause_of_everything_survives_a_restart() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        torrents.set_paused(true).await.unwrap();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let second = rig.boot();
        second.restore().await.unwrap();
        assert!(second.is_paused());
        let job = second.submit(grab(&pack)).await.unwrap().job;
        assert_eq!(job.state, TorrentState::Submitted);
        assert!(rig.fake.log().is_empty(), "nothing is sent");
        second.set_paused(false).await.unwrap();
        let job = second.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed);
        rig.database.close().await;
    }
}

/// Real-Debrid lists finished torrents for years, also those whose files it has thrown away.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_item_without_its_files_is_not_used() {
    for rig in Rig::each(Options::real_debrid).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let mut old = rig.fake.users_item(&pack, Stage::Expired);
        refused(&rig, torrents.submit(strict(&pack)).await).await;
        // The same when the first look gets no answer.
        rig.fake
            .fault(Call::List, When::Once, ApiFault::Status(502));
        let id = torrents.store(strict(&pack)).await.id;
        let reason = torrents.finish_job(id).await.last_error.unwrap();
        assert!(reason.contains("is not finished"), "{reason}");
        torrents.detach(SONARR, &[id]).await.unwrap();
        assert_eq!(rig.fake.calls(Call::Add), 0);
        // The second time it is the item of an earlier job.
        for _ in 0..2 {
            // Two adds of one process are 20 seconds apart.
            let torrents = rig.boot();
            let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
            let job = torrents.finish_job(id).await;
            assert_eq!(job.state, TorrentState::Completed, "{job:?}");
            let made = job.remote_id.unwrap();
            assert_ne!(made, old);
            rig.fake.expire_item(&made);
            torrents.detach(SONARR, &[id]).await.unwrap();
            old = made;
        }
        rig.database.close().await;
    }
}

/// An outage, or an item that finished just now, says nothing against its files.
#[tokio::test(flavor = "multi_thread")]
async fn an_item_that_is_not_known_to_be_empty_is_not_added_again() {
    for rig in Rig::each(Options::real_debrid).await {
        let torrents = rig.boot();
        let (pack, film) = (season("Pack"), Pack::single("Film.mkv", 900_000));
        rig.hold(&pack, Supply::Cached);
        rig.hold(&film, Supply::Cached);
        let held = rig.fake.users_item(&pack, Stage::Ready);
        for new in [strict(&pack), grab(&pack)] {
            rig.fake
                .fault(Call::Check, When::Once, ApiFault::error("19"));
            let id = torrents.submit(new).await.unwrap().job.id;
            let job = torrents.finish_job(id).await;
            assert_eq!(job.state, TorrentState::Completed, "{job:?}");
            assert_eq!(job.remote_id.as_deref(), Some(held.as_str()));
            torrents.detach(SONARR, &[id]).await.unwrap();
        }
        assert_eq!(rig.fake.calls(Call::Check), 4, "each was asked about again");
        // Another finished item can serve meanwhile.
        let other = rig.fake.users_item(&pack, Stage::Ready);
        rig.fake
            .fault(Call::Check, When::Once, ApiFault::error("19"));
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        let job = torrents.finish_job(id).await;
        assert_eq!(job.remote_id.as_deref(), Some(other.as_str()), "{job:?}");
        rig.fake.shape(&film, Shape::LinkMissing);
        let held = rig.fake.users_item(&film, Stage::Ready);
        let id = torrents.submit(grab(&film)).await.unwrap().job.id;
        let job = torrents.bring_to(id, TorrentState::Verifying).await;
        assert_eq!(job.remote_id.as_deref(), Some(held.as_str()));
        assert_eq!(rig.fake.calls(Call::Add), 0);
        rig.database.close().await;
    }
}

/// The account has no free slot, so the service keeps the torrent in its own queue. That can
/// take longer than a download may stand still.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_in_the_services_own_queue_waits_for_as_long_as_it_takes() {
    let full = || Options {
        active_limit: 0,
        ..Options::torbox()
    };
    for rig in Rig::each(full).await {
        let mut torrents = rig.boot();
        Arc::get_mut(&mut torrents).unwrap().timing.stall = Duration::from_millis(600);
        // They start without a file list. The second one is finished at once.
        let cases = [
            (season("Pack"), Stage::Resolving, "no details"),
            (
                Pack::single("Film.mkv", 900_000),
                Stage::Ready,
                "does not list the finished files",
            ),
        ];
        for (pack, ..) in &cases {
            rig.hold(pack, Supply::Download { rate: 100_000 });
        }
        rig.fake.shape(&cases[1].0, Shape::FileMissing);
        let mut ids = Vec::new();
        for (pack, ..) in &cases {
            let magnet = pack.magnet();
            let input = Input::Magnet(&magnet);
            let link = NewTorrent {
                input,
                ..grab(pack)
            };
            let asked = Instant::now();
            ids.push(torrents.submit(link).await.unwrap().job.id);
            assert!(asked.elapsed() < QUICK.answer, "the service has it");
        }
        for _ in 0..2 {
            tokio::time::sleep(Duration::from_millis(700)).await;
            // What failed in between is over once the service says that it still has them.
            rig.database
                .exec("UPDATE torrent_jobs SET attempts = 3")
                .await;
            for &id in &ids {
                torrents.drive(rig.job(id).await, None, None).await;
                let job = rig.job(id).await;
                assert_eq!(job.state, TorrentState::Resolving, "{job:?}");
                assert!(job.retry_at.is_some() && job.attempts == 0, "{job:?}");
                assert!(job.last_error.unwrap().contains("in its own queue"));
            }
        }
        // Only from now on they can stand still, and what failed before no longer counts.
        let last = format!("UPDATE torrent_jobs SET attempts = {MAX_ATTEMPTS}");
        rig.database.exec(&last).await;
        for (&id, (pack, stage, _)) in ids.iter().zip(&cases) {
            rig.fake.users_item(pack, stage.clone());
            torrents.drive(rig.job(id).await, None, None).await;
            assert!(rig.job(id).await.state.is_active(), "its clock starts anew");
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
        for (&id, (.., why)) in ids.iter().zip(&cases) {
            torrents.drive(rig.job(id).await, None, None).await;
            let job = rig.job(id).await;
            assert_eq!(job.state, TorrentState::Failed);
            assert!(job.last_error.as_ref().unwrap().contains(why), "{job:?}");
        }
        rig.database.close().await;
    }
}

/// Somebody took it out of the service's own queue. Trying again adds it again.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_vanished_from_the_services_own_queue_can_be_added_again() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let entry = rig.fake.users_item(&pack, Stage::Queued);
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        torrents.bring_to(id, TorrentState::Resolving).await;
        rig.fake.remove_item(&entry);
        // At first it could only be late.
        tokio::time::sleep(QUICK.settle).await;
        let last = format!("UPDATE torrent_jobs SET attempts = {MAX_ATTEMPTS}");
        rig.database.exec(&last).await;
        torrents.drive(rig.job(id).await, None, None).await;
        assert_eq!(rig.job(id).await.state, TorrentState::Failed);
        torrents.retry(id).await.unwrap().expect("it failed");
        let job = torrents.finish_job(id).await;
        assert_eq!(job.state, TorrentState::Completed);
        rig.database.close().await;
    }
}

/// All slots are taken. The account's new downloads wait, and nothing is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_full_account_holds_new_downloads_for_a_while() {
    for (options, error) in [
        (Options::torbox as fn() -> Options, "COOLDOWN_LIMIT"),
        (Options::real_debrid, "21"),
    ] {
        for rig in Rig::each(options).await {
            let torrents = rig.boot();
            let pack = season("Pack");
            rig.hold(&pack, FAST);
            rig.fake
                .fault(Call::Add, When::Once, ApiFault::error(error));
            torrents.running_for_long();
            let id = torrents.store(grab(&pack)).await.id;
            torrents.drive(rig.job(id).await, None, None).await;
            let job = rig.job(id).await;
            assert!(job.state.is_active() && job.retry_at.is_some(), "{job:?}");
            assert_eq!(job.intent, None, "nothing was started");
            assert_eq!(job.attempts, 0, "a wait is no failure");
            let account = rig.db().debrid_account(ACCOUNT).await.unwrap().unwrap();
            assert_eq!(account.state, AccountState::Quota);
            let due = rig.db().due_torrents(now_ms(), 10).await.unwrap();
            assert!(due.is_empty(), "{due:?}");

            let after = account.retry_at.max(job.retry_at).unwrap();
            let due = rig.db().due_torrents(after + 1, 10).await.unwrap();
            assert_eq!(due.len(), 1, "the hold ends by its time");
            // A new client: this one adds to Real-Debrid only every 20 seconds.
            let job = rig.boot().finish_job(id).await;
            assert_eq!(job.state, TorrentState::Completed);
            rig.database.close().await;
        }
    }
}

/// The user deletes the item while it downloads. A retry asks for the torrent anew.
#[tokio::test(flavor = "multi_thread")]
async fn a_lost_item_fails_the_job_and_a_retry_adds_it_again() {
    for rig in Rig::all().await {
        let pack = season("Pack");
        rig.hold(&pack, Supply::Download { rate: 100_000 });
        let first = rig.boot();
        let job = first.submit(grab(&pack)).await.unwrap().job;
        let job = first.bring_to(job.id, TorrentState::Downloading).await;
        // A client that did not see the add does not make up excuses for the item.
        let mut torrents = rig.boot();
        Arc::get_mut(&mut torrents).unwrap().timing.settle = Duration::from_millis(1);
        rig.fake.remove_item(job.remote_id.as_deref().unwrap());
        let job = torrents.finish_job(job.id).await;
        assert_eq!((job.state, &job.remote_id), (TorrentState::Failed, &None));
        assert!(job.client_visible, "{job:?}");

        rig.fake.hold(&pack, FAST);
        let torrents = rig.boot();
        torrents.retry(job.id).await.unwrap().unwrap();
        let job = torrents.finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert_eq!(rig.fake.items().len(), 1);
        rig.database.close().await;
    }
}

/// Somebody selected other files in the account. Once they removed that item, the first
/// retry adds the torrent anew.
#[tokio::test(flavor = "multi_thread")]
async fn a_wrong_selection_is_forgotten_with_its_item() {
    for state in [TorrentState::Resolving, TorrentState::Verifying] {
        for rig in Rig::each(Options::real_debrid).await {
            let pack = season("Pack");
            rig.hold(&pack, FAST);
            let theirs = rig.fake.users_item_with(&pack, Stage::Ready, &[0]);
            let torrents = rig.boot();
            torrents.running_for_long();
            // As long as this is set, one file is all that the job wants.
            let blocked = vec!["*Two*".to_owned()];
            torrents.queue.update_rules(|r| r.blocklist = blocked);
            let mut job = torrents.store(grab(&pack)).await;
            while job.state != state {
                torrents.step(&mut job, None).await.unwrap();
                job = rig.job(job.id).await;
            }
            torrents.queue.update_rules(|r| r.blocklist.clear());
            let job = torrents.finish_job(job.id).await;
            assert_eq!(job.state, TorrentState::Failed, "{state:?}: {job:?}");
            assert!(job.last_error.unwrap().contains("selected"), "{state:?}");

            rig.fake.remove_item(&theirs);
            let torrents = rig.boot();
            torrents.retry(job.id).await.unwrap().unwrap();
            let job = torrents.finish_job(job.id).await;
            assert_eq!(job.state, TorrentState::Completed, "{state:?}: {job:?}");
            rig.database.close().await;
        }
    }
}

/// A tracker with a passkey is never passed on, so a download could wait for ever. What the
/// service has already does not need it.
#[tokio::test(flavor = "multi_thread")]
async fn a_torrent_that_lost_its_trackers_is_taken_only_when_it_is_ready() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        for (name, supply, ready) in [("Pack", FAST, false), ("Other Pack", Supply::Cached, true)] {
            let pack = Pack::builder(name)
                .tracker("http://t.example/0123456789abcdef/announce")
                .file("Part One.mkv", 900_000)
                .build();
            rig.hold(&pack, supply);
            let result = torrents.submit(grab(&pack)).await;
            if ready {
                let job = torrents.finish_job(result.unwrap().job.id).await;
                assert_eq!(job.state, TorrentState::Completed);
            } else {
                let reason = refused(&rig, result).await;
                assert!(reason.contains("none of its trackers"), "{reason}");
            }
        }
        assert_eq!(rig.fake.downloads_started(), [] as [&str; 0]);
        rig.database.close().await;
    }
}

/// `count` downloads of one account that run for a while.
async fn downloads(rig: &Rig, torrents: &Arc<Torrents>, count: usize) -> Vec<TorrentJob> {
    let mut jobs = Vec::new();
    for n in 0..count {
        let pack = season(&format!("Pack Number {n}"));
        rig.hold(&pack, Supply::Download { rate: 100_000 });
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        jobs.push(torrents.bring_to(id, TorrentState::Downloading).await);
    }
    jobs
}

/// Starts what is due and waits until it is done.
async fn round(torrents: &Arc<Torrents>) {
    let mut running = JoinSet::new();
    torrents.start_due(&mut running).await;
    while let Some(ended) = running.join_next().await {
        ended.unwrap();
    }
}

/// Many downloads of one account cost a listing now and then, not a request each. Each keeps
/// its own pace.
#[tokio::test(flavor = "multi_thread")]
async fn many_downloads_are_looked_after_together() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let jobs = downloads(&rig, &torrents, 5).await;
        let next = |job: &TorrentJob| torrents.watched().get(&job.id).unwrap().next;
        let due = |jobs: &[TorrentJob]| torrents.all_rest(jobs, Duration::ZERO);
        torrents.all_rest(&jobs, Duration::from_mins(5));
        // The first one is old, so it is asked about less often.
        let old = format!(
            "UPDATE torrent_jobs SET generation = 1 WHERE name = '{}'",
            jobs[0].name
        );
        rig.database.exec(&old).await;
        let stamp = rig.job(jobs[1].id).await.stamp();
        let delayed = rig.db().delay_torrent(&stamp, 0, "an outage", now_ms());
        assert!(delayed.await.unwrap());
        due(&jobs[4..]);
        let (items, lists) = (rig.fake.calls(Call::Item), rig.fake.calls(Call::List));
        round(&torrents).await;
        assert_eq!(rig.fake.calls(Call::Item), items, "no request for each");
        assert_eq!(rig.fake.calls(Call::List), lists + 1);
        for job in &jobs {
            assert_eq!(torrents.live(job.id).speed, 100_000);
            let stored = rig.job(job.id).await;
            assert_eq!((stored.last_error, stored.attempts), (None, 0));
        }
        assert!(
            next(&jobs[0]) > next(&jobs[1]) + 60_000,
            "each at its own pace"
        );

        // One that was not on the pages is left alone until it is due. Then it is looked up by
        // itself, and only that one.
        rig.fake
            .hide_from_list(jobs[0].remote_id.as_deref().unwrap(), true);
        torrents.all_rest(&jobs, Duration::from_mins(5));
        due(&jobs[4..]);
        round(&torrents).await;
        round(&torrents).await;
        assert_eq!(rig.fake.calls(Call::Item), items);
        due(&jobs);
        round(&torrents).await;
        assert_eq!(rig.fake.calls(Call::Item), items);
        round(&torrents).await;
        assert_eq!(rig.fake.calls(Call::Item), items + 1);
        rig.database.close().await;
    }
}

/// While the list is broken all downloads wait, longer each time. Then one of them tells
/// whether only the list is broken: if so, each is looked up by itself for a while.
#[tokio::test(flavor = "multi_thread")]
async fn a_broken_list_does_not_hide_finished_downloads() {
    for rig in Rig::each(Options::torbox).await {
        let mut torrents = rig.boot();
        let timing = &mut Arc::get_mut(&mut torrents).unwrap().timing;
        (timing.backoff, timing.backoff_most) = (Duration::from_mins(1), Duration::from_mins(30));
        let jobs = downloads(&rig, &torrents, 4).await;
        rig.fake
            .fault(Call::List, When::Always, ApiFault::Status(502));
        rig.fake
            .fault(Call::Item, When::Always, ApiFault::Status(502));
        let items = rig.fake.calls(Call::Item);
        let asked = || rig.fake.calls(Call::Item) - items;
        for (round_no, minutes, looks) in [(1, 1, 0), (2, 2, 0), (3, 4, 1), (4, 8, 2)] {
            torrents.all_rest(&jobs, Duration::ZERO);
            let asked_at = now_ms();
            round(&torrents).await;
            assert_eq!(asked(), looks, "round {round_no}");
            for job in &jobs {
                let wait = torrents.watched().get(&job.id).unwrap().next - asked_at;
                assert!(wait >= minutes * 60_000, "round {round_no}: {wait}");
                assert_eq!(rig.job(job.id).await.attempts, 0);
            }
        }
        // The service is back, but its list is not.
        rig.fake.clear_faults();
        rig.fake
            .fault(Call::List, When::Always, ApiFault::Status(502));
        torrents.all_rest(&jobs, Duration::ZERO);
        round(&torrents).await;
        let lists = rig.fake.calls(Call::List);
        round(&torrents).await;
        assert_eq!((asked(), rig.fake.calls(Call::List)), (3 + 4, lists));

        // The next try of the list ends the trouble.
        rig.fake.clear_faults();
        torrents.listings().get_mut(&ACCOUNT).unwrap().next = 0;
        torrents.all_rest(&jobs, Duration::ZERO);
        round(&torrents).await;
        assert_eq!(rig.fake.calls(Call::List), lists + 1);
        assert!(torrents.listings().is_empty());
        rig.database.close().await;
    }
}

/// The worker by itself: it finds due jobs, waits as long as they say and sleeps after.
#[tokio::test(flavor = "multi_thread")]
async fn the_worker_finishes_what_is_submitted() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let worker = tokio::spawn({
            let torrents = Arc::clone(&torrents);
            async move { torrents.run().await }
        });
        let pack = season("Pack");
        rig.hold(&pack, Supply::Download { rate: 5_000_000 });
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        let started = Instant::now();
        while rig.job(id).await.state != TorrentState::Completed {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "{:?}",
                rig.job(id).await
            );
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(!worker.is_finished());
        worker.abort();
        let _ = worker.await;
        let finished = TorrentQuery {
            list: TorrentList::Finished,
            limit: 10,
            ..TorrentQuery::default()
        };
        assert_eq!(rig.db().torrent_page(&finished).await.unwrap().1, 1);
        rig.database.close().await;
    }
}

/// The application stops while a submission waits for the service. Nothing keeps running,
/// and the next start finds what the service made of it.
#[tokio::test(flavor = "multi_thread")]
async fn a_stop_ends_the_worker_and_open_submissions() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        torrents.crash.arm(Point::AddAnswered);
        let worker = tokio::spawn({
            let torrents = Arc::clone(&torrents);
            async move { torrents.run().await }
        });
        let submission = tokio::spawn({
            let (torrents, pack) = (Arc::clone(&torrents), pack.clone());
            async move { torrents.submit(grab(&pack)).await }
        });
        torrents.crash.reached().await;
        let stopped = tokio::time::timeout(Duration::from_secs(5), torrents.stop());
        stopped.await.expect("it stops at once");
        assert_eq!(torrents.busy.jobs().len(), 0);
        worker.await.unwrap();
        let job = submission.await.unwrap().unwrap().job;
        assert_eq!(job.state, TorrentState::Adding, "it was not refused");

        let job = rig.boot().finish_job(job.id).await;
        assert_eq!(job.state, TorrentState::Completed, "{job:?}");
        assert_eq!(rig.fake.created().len(), 1);
        rig.database.close().await;
    }
}

/// An item as a service lists it, for what the simulated ones never show.
fn item(id: &str, state: RemoteState, files: &[(&str, u64)]) -> Remote {
    let files = files
        .iter()
        .enumerate()
        .map(|(n, (path, size))| RemoteFile {
            id: n.to_string().into(),
            path: path.split('/').map(str::to_owned).collect(),
            size: *size,
            selected: true,
        });
    Remote {
        id: id.to_owned().into(),
        hash: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        other_hashes: Vec::new(),
        name: "Pack".to_owned(),
        state,
        files: files.collect(),
        added_at: None,
    }
}

const RUNNING: RemoteState = RemoteState::Downloading {
    done: 5,
    total: 900,
    speed: 1,
    seeds: 1,
};

/// `TorBox` can download a magnet link before it lists its files. That is a download, with
/// the clock of one, and what is in it is checked as soon as it is listed.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_without_a_file_list_counts_as_one() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let account = torrents.accounts.get(ACCOUNT).unwrap();
        let link = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567";
        let (pack, id) = (season("Pack"), "7".to_owned().into());
        let new = NewTorrent {
            input: Input::Magnet(link),
            ..grab(&pack)
        };
        let mut job = torrents.store(new).await;
        torrents.have(&mut job, &id, None).await.unwrap();
        let mut job = rig.job(job.id).await;
        assert_eq!(job.state, TorrentState::Resolving);
        let unlisted = item("7", RUNNING, &[]);
        let step = torrents.resolve_as(&mut job, &account, &unlisted, None);
        step.await.unwrap();
        let mut job = rig.job(job.id).await;
        assert_eq!((job.state, job.manifest), (TorrentState::Downloading, None));
        assert!(matches!(
            torrents.note(&mut job, &unlisted).await,
            Err(Stop::Rest)
        ));

        let listed = item("7", RUNNING, &[("Pack/Part One.mkv", 900)]);
        let mut job = rig.job(job.id).await;
        torrents.note(&mut job, &listed).await.unwrap();
        let mut job = rig.job(job.id).await;
        assert_eq!(job.state, TorrentState::Resolving);
        let step = torrents.resolve_as(&mut job, &account, &listed, None);
        step.await.unwrap();
        let mut job = rig.job(job.id).await;
        assert_eq!(job.state, TorrentState::Downloading);
        assert!(job.manifest.is_some() && job.name == "Pack");

        // A selection can take a moment to show, and then the item is broken.
        let unselected = item(
            "7",
            RemoteState::NeedsSelection,
            &[("Pack/Part One.mkv", 900)],
        );
        assert!(matches!(
            torrents.note(&mut job, &unselected).await,
            Err(Stop::Rest)
        ));
        job.progress_at = Some(now_ms() - ms(QUICK.settle));
        assert!(matches!(
            torrents.note(&mut job, &unselected).await,
            Err(Stop::End(_))
        ));
        rig.database.close().await;
    }
}

/// A slow download can go on without new bytes, as Real-Debrid counts in whole percents. One
/// without a speed stands still from the look that finds it so, or from the end of a hold.
#[tokio::test(flavor = "multi_thread")]
async fn a_download_tells_how_long_it_stood_still() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        let mut job = torrents.store(grab(&pack)).await;
        (job.done_bytes, job.total_bytes) = (5, 900);
        job.progress_at = Some(now_ms() - 15_000);
        let look = async |job: &TorrentJob, done: u64, speed: u64| {
            let state = RemoteState::Downloading {
                done,
                total: 900,
                speed,
                seeds: 1,
            };
            let mut job = job.clone();
            let stop = torrents.note(&mut job, &item("7", state, &[])).await;
            assert!(matches!(stop, Err(Stop::Rest)));
            torrents.live(job.id).idle_ms
        };
        let since = now_ms() - 10_000;
        torrents.show(job.id, |live| live.still_since = Some(since));
        assert_eq!(look(&job, 5, 1).await, 0, "it has a speed");
        assert!(look(&job, 5, 0).await < 5_000, "the first look without one");
        torrents.show(job.id, |live| live.still_since = Some(since));
        assert!((10_000..15_000).contains(&look(&job, 5, 0).await));
        job.progress_at = Some(now_ms());
        assert!(look(&job, 5, 0).await < 5_000, "a hold ended");
        torrents.show(job.id, |live| live.still_since = Some(since));
        assert_eq!(look(&job, 6, 0).await, 0, "new bytes");
        rig.database.close().await;
    }
}

/// A service that never answers an add clearly gets it less and less often, and in the end a
/// person has to look. What the last add did is still found out.
#[tokio::test(flavor = "multi_thread")]
async fn an_add_without_an_answer_is_not_repeated_for_ever() {
    for rig in Rig::each(Options::torbox).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, Supply::Cached);
        rig.fake.fault(Call::Add, When::Always, ApiFault::NoWork);
        let id = torrents.store(strict(&pack)).await.id;
        for attempts in 1..=2 {
            torrents.drive(rig.job(id).await, None, None).await;
            let job = rig.job(id).await;
            assert_eq!((job.state, job.attempts), (TorrentState::Adding, attempts));
        }
        let last = format!("UPDATE torrent_jobs SET attempts = {MAX_ATTEMPTS}");
        rig.database.exec(&last).await;
        torrents.drive(rig.job(id).await, None, None).await;
        let job = rig.job(id).await;
        assert_eq!(job.state, TorrentState::Failed);
        assert!(job.intent.is_some(), "it is still open");
        torrents.settle_all().await;
        assert_eq!(rig.job(id).await.intent, None);
        rig.database.close().await;
    }
}

/// While one job waits for a service, a backup or a repair can stop all writes, and other
/// jobs go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_that_waits_for_a_service_holds_up_no_writes() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let id = torrents.store(grab(&pack)).await.id;
        torrents.crash.arm(Point::AddAnswered);
        let worker = tokio::spawn({
            let torrents = Arc::clone(&torrents);
            async move { torrents.finish_job(id).await }
        });
        torrents.crash.reached().await;
        let pause = tokio::time::timeout(Duration::from_secs(1), rig.db().pause_writes());
        drop(pause.await.expect("nobody holds a permit"));
        torrents.crash.go_on.notify_one();
        assert_eq!(worker.await.unwrap().state, TorrentState::Completed);
        rig.database.close().await;
    }
}

/// Everything is paused while a submission waits. It is accepted at once, and rests.
#[tokio::test(flavor = "multi_thread")]
async fn a_pause_ends_the_wait_of_a_submission() {
    for rig in Rig::each(Options::real_debrid).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        torrents.crash.arm(Point::AddAnswered);
        let submission = tokio::spawn({
            let (torrents, pack) = (Arc::clone(&torrents), pack.clone());
            async move { torrents.submit(grab(&pack)).await }
        });
        torrents.crash.reached().await;
        torrents.set_paused(true).await.unwrap();
        torrents.crash.go_on.notify_one();
        let answered = tokio::time::timeout(Duration::from_secs(2), submission);
        let job = answered
            .await
            .expect("it does not wait on")
            .unwrap()
            .unwrap()
            .job;
        assert!(job.state.is_active(), "{job:?}");
        rig.database.close().await;
    }
}

/// After an outage it is not known what an add did. Only an answer of the service ends that.
#[tokio::test(flavor = "multi_thread")]
async fn a_failed_search_forgets_nothing() {
    for rig in Rig::each(Options::real_debrid).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let id = torrents.store(grab(&pack)).await.id;
        Arc::clone(&torrents).crash_at(id, Point::AddAnswered).await;
        torrents.detach(SONARR, &[id]).await.unwrap();
        rig.fake
            .fault(Call::List, When::Always, ApiFault::Status(502));
        tokio::time::sleep(QUICK.search).await;
        assert!(!torrents.settle(&rig.job(id).await).await);
        assert!(
            rig.job(id).await.intent.is_some(),
            "the search is late, not over"
        );
        rig.fake.clear_faults();
        torrents.settle_all().await;
        assert_eq!(
            rig.job(id).await.remote_id,
            rig.fake.created().first().cloned()
        );
        rig.database.close().await;
    }
}

/// The client removes a job whose add is not on its way yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_removed_job_adds_nothing_any_more() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        torrents.crash.arm(Point::AddRecorded);
        let submission = tokio::spawn({
            let (torrents, pack) = (Arc::clone(&torrents), pack.clone());
            async move { torrents.submit(grab(&pack)).await }
        });
        torrents.crash.reached().await;
        let id = rig.db().client_torrents(SONARR).await.unwrap()[0].id;
        torrents.detach(SONARR, &[id]).await.unwrap();
        let answered = tokio::time::timeout(Duration::from_secs(2), submission);
        let job = answered
            .await
            .expect("it does not wait on")
            .unwrap()
            .unwrap()
            .job;
        assert_eq!(job.state, TorrentState::Cancelled);
        torrents.settle_all().await;
        assert_eq!(rig.fake.created(), [] as [&str; 0]);
        assert_eq!(rig.fake.calls(Call::Add), 0);
        rig.database.close().await;
    }
}

/// Real-Debrid takes an add every 20 seconds, also right after a restart. The next job waits
/// without asking anything, and `TorBox` needs no look before a first add.
#[tokio::test(flavor = "multi_thread")]
async fn a_job_waits_for_its_turn_without_asking() {
    for rig in Rig::all().await {
        let mut torrents = rig.boot();
        let timing = &mut Arc::get_mut(&mut torrents).unwrap().timing;
        timing.between_adds = Duration::from_mins(1);
        let (first, second) = (season("Pack"), season("Next Pack"));
        rig.hold(&first, FAST);
        rig.hold(&second, FAST);
        if !rig.is_torbox() {
            let (id, now) = (torrents.store(grab(&first)).await.id, now_ms());
            torrents.drive(rig.job(id).await, None, None).await;
            assert!(rig.job(id).await.retry_at.unwrap() > now + 50_000);
            assert!(rig.fake.log().is_empty(), "nothing was asked");
            torrents.detach(SONARR, &[id]).await.unwrap();
        }
        torrents.running_for_long();
        torrents.submit(grab(&first)).await.unwrap();
        torrents.at_rest().await;
        let looks = usize::from(!rig.is_torbox());
        assert_eq!(rig.fake.calls(Call::List), looks);

        let id = torrents.store(grab(&second)).await.id;
        let (asked, now) = (rig.fake.log().len(), now_ms());
        torrents.drive(rig.job(id).await, None, None).await;
        let job = rig.job(id).await;
        if rig.is_torbox() {
            assert_eq!(rig.fake.calls(Call::Add), 2);
        } else {
            assert_eq!(rig.fake.log().len(), asked, "nothing was asked");
            assert_eq!((job.state, job.attempts), (TorrentState::Submitted, 0));
            assert!(job.retry_at.unwrap() > now + 50_000, "{job:?}");
        }
        rig.database.close().await;
    }
}

/// What a magnet link holds is known only once the service lists it. The submission waits for
/// that, so nobody is told yes too early.
#[tokio::test(flavor = "multi_thread")]
async fn a_magnet_link_is_refused_for_its_files_at_once() {
    for rig in Rig::all().await {
        let torrents = rig.boot();
        let pack = Pack::builder("Pack")
            .file("a.rar", 9)
            .file("a.r00", 9)
            .build();
        rig.hold(&pack, FAST);
        let link = pack.magnet();
        let new = NewTorrent {
            input: Input::Magnet(&link),
            ..grab(&pack)
        };
        let reason = refused(&rig, torrents.submit(new).await).await;
        assert!(reason.contains("in archives"), "{reason}");
        rig.database.close().await;
    }
}

/// An account can hold a torrent twice, after a crash or when two apps grabbed it in the same
/// moment. One of the items serves the job.
#[tokio::test(flavor = "multi_thread")]
async fn one_of_two_items_is_enough() {
    for rig in Rig::each(Options::real_debrid).await {
        let torrents = rig.boot();
        let pack = season("Pack");
        rig.hold(&pack, FAST);
        let items = [(); 2].map(|()| rig.fake.users_item(&pack, Stage::Downloading));
        let id = torrents.submit(grab(&pack)).await.unwrap().job.id;
        let job = rig.job(id).await;
        assert_eq!(job.state, TorrentState::Downloading, "{job:?}");
        assert!(items.contains(job.remote_id.as_ref().unwrap()));
        assert_eq!(rig.fake.calls(Call::Add), 0);
        assert_eq!(rig.fake.touched(), []);
        rig.database.close().await;
    }
}

/// A job that ends before it adds anything leaves the turn to the next one.
#[tokio::test(flavor = "multi_thread")]
async fn an_unused_turn_goes_to_the_next_job() {
    for rig in Rig::each(Options::real_debrid).await {
        let mut torrents = rig.boot();
        let timing = &mut Arc::get_mut(&mut torrents).unwrap().timing;
        timing.between_adds = Duration::from_mins(1);
        let (first, second) = (season("Pack"), season("Next Pack"));
        rig.hold(&first, FAST);
        rig.hold(&second, FAST);
        rig.fake.users_item_with(&first, Stage::Ready, &[0]);
        torrents.running_for_long();
        refused(&rig, torrents.submit(grab(&first)).await).await;
        torrents.submit(grab(&second)).await.unwrap();
        assert_eq!(rig.fake.calls(Call::Add), 1);
        rig.database.close().await;
    }
}

#[tokio::test]
async fn ended_work_does_not_take_another_step() {
    let (end, sent) = (CancellationToken::new(), AtomicBool::new(false));
    end.cancel();
    until(&end, async { sent.store(true, Ordering::Relaxed) }).await;
    assert!(!sent.load(Ordering::Relaxed));
}
