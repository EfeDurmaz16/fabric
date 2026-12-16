#[tokio::test]
async fn adaptive_wait_opens_one_busy_slot_without_releasing_the_reservation() {
    use fabric_core::managed::launch::AgentState;

    let mut b = limited_bench(2000, 2048, 3);
    let (monitor, cpu) = adaptive::Monitor::controlled();
    Arc::get_mut(&mut b.runner).unwrap().adaptive =
        Some(monitor.with_active_slots(std::num::NonZeroU16::MIN));
    let distinct = |n| {
        let mut req = request(n);
        req.token.job = JobId::from_bytes([n; 16]);
        req.policy.placement.disk_bytes = 1;
        req
    };
    let (first, second, third) = (distinct(1), distinct(2), distinct(3));
    assert_eq!(
        b.runner.launch(None, first.clone()).await,
        LaunchAnswer::Accepted
    );
    until("started", || names(&b.host).contains(&"started")).await;
    let activity = &b.runner.first_activity;
    let start = Instant::now();
    let other = GrantToken {
        generation: Generation::FIRST.next().unwrap(),
        ..first.token
    };
    activity.phase(other, start, AgentState::WaitingForModel);
    cpu(10);
    assert_eq!(
        b.runner.launch(None, second.clone()).await,
        refused(LaunchRefusal::AtCapacity)
    );
    activity.phase(first.token, start, AgentState::WaitingForModel);
    cpu(95);
    assert_eq!(
        b.runner.launch(None, second.clone()).await,
        refused(LaunchRefusal::AtCapacity)
    );
    cpu(10);
    activity.phase(first.token, start, AgentState::ExecutingTool);
    assert_eq!(
        b.runner.launch(None, second.clone()).await,
        refused(LaunchRefusal::AtCapacity)
    );
    assert!(!b.runner.taken_path(second.token.attempt).exists());
    // Poll the worker's real approval future first, then leave that
    // decision pending throughout both launch checks.
    let permission = activity.ask(first.token, start, "read");
    tokio::pin!(permission);
    tokio::select! {
        biased;
        _ = &mut permission => panic!("permission ended before the next launch"),
        result = b.runner.launch(None, second.clone()) => assert_eq!(result, LaunchAnswer::Accepted),
    }
    until("both started", || {
        names(&b.host).iter().filter(|n| **n == "started").count() == 2
    })
    .await;
    activity.phase(second.token, start, AgentState::WaitingForInput);
    // A third launch would fit both the busy budget and three hard slots.
    // The two waiting attempts still own both CPU reservations.
    assert_eq!(
        b.runner.launch(None, third.clone()).await,
        refused(LaunchRefusal::AtCapacity)
    );
    assert!(!b.runner.taken_path(third.token.attempt).exists());
    for (n, grant) in [(1, first), (2, second)] {
        b.runner
            .instruct(
                None,
                grant.token,
                Instruction::Stop {
                    reason: "done".into(),
                },
            )
            .await;
        ended(&b, n).await;
    }
}
