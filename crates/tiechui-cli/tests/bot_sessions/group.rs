use super::*;

fn last_prompt(request: &wiremock::Request) -> (String, bool) {
    let payload: Value = serde_json::from_slice(&request.body).unwrap();
    let messages = payload["messages"].as_array().unwrap();
    let last = messages.iter().rev().find(|m| m["role"] == "user").unwrap();
    let content = &last["content"];
    let text = content
        .as_str()
        .unwrap_or_else(|| content[0]["text"].as_str().unwrap());
    (text.to_owned(), messages.last().unwrap()["role"] == "tool")
}

fn trigger(prompt: &str) -> &str {
    prompt
        .rsplit("</quoted_room_history>")
        .next()
        .unwrap()
        .trim()
}

fn sse(body: String) -> ResponseTemplate {
    ResponseTemplate::new(200)
        .insert_header("content-type", "text/event-stream")
        .set_body_string(body)
}

fn assign() -> String {
    sse_tool_calls(&[
        (
            "task",
            "bot_group_handoff",
            json!({"to":"开发","task":"实现登录，参考 @测试 的建议"}),
        ),
        (
            "review",
            "bot_group_ask",
            json!({"to":"测试","question":"复核登录方案"}),
        ),
    ])
}

struct Room {
    client: Client,
    mock: MockServer,
    params: Value,
    members: Value,
    home: PathBuf,
    temp: TempDir,
}

impl Room {
    async fn new(respond: impl wiremock::Respond + 'static) -> Self {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("profile");
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(respond)
            .mount(&mock)
            .await;
        write_providers_and_config(&home, &mock.uri(), &mock.uri());
        let mut client = spawn_app_server(temp.path(), &home, temp.path());
        let mut ids = Vec::new();
        for name in ["产品", "开发", "测试"] {
            let bot = client
                .ok("bots/create", json!({"name":name,"permission_mode":"yolo"}))
                .await;
            ids.push(bot["id"].clone());
        }
        let group = client
            .ok(
                "bots/groups/create",
                json!({"name":"登录重构","member_bot_ids":ids}),
            )
            .await;
        let params = json!({"group_id":group["id"]});
        Self {
            client,
            mock,
            params,
            members: group["members"].clone(),
            home,
            temp,
        }
    }

    async fn send(&mut self, text: &str) -> Value {
        let mut params = self.params.clone();
        params["content"] = json!([{"kind":"text","text":text}]);
        self.client.ok("bots/groups/send", params).await["message"].clone()
    }

    async fn wait(&mut self, ready: impl Fn(&[Value]) -> bool) -> Vec<Value> {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);
        loop {
            let read = self
                .client
                .ok("bots/groups/read", self.params.clone())
                .await;
            let rows = read["messages"].as_array().unwrap();
            if ready(rows) {
                return rows.clone();
            }
            assert!(tokio::time::Instant::now() < deadline, "{rows:#?}");
            tokio::time::sleep(Duration::from_millis(35)).await;
        }
    }

    async fn settled(&mut self) -> Vec<Value> {
        self.wait(|rows| {
            rows.iter().all(|row| {
                row["turns"].as_array().unwrap().iter().all(|t| {
                    !matches!(t["status"].as_str(), Some("running" | "waiting" | "queued"))
                })
            })
        })
        .await
    }

    async fn cli(&self, member: usize, args: &[&str]) -> Result<Value, String> {
        let sid = self.members[member]["session_id"].as_str().unwrap();
        let out = tokio::time::timeout(
            Duration::from_secs(10),
            Command::new(env!("CARGO_BIN_EXE_chui"))
                .kill_on_drop(true)
                .env("HOME", self.temp.path())
                .env("TIECHUI_HOME", &self.home)
                .env(
                    "CHUI_BOT_SESSION_FILE",
                    self.home
                        .join("run")
                        .join(format!("bot-session-{sid}.json")),
                )
                .args(["bot", "group"])
                .args(args)
                .arg("--json")
                .output(),
        )
        .await
        .unwrap()
        .unwrap();
        if out.status.success() {
            Ok(serde_json::from_slice(&out.stdout).unwrap())
        } else {
            Err(String::from_utf8(out.stderr).unwrap())
        }
    }
}

fn requests(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|m| !m["peer_request"].is_null())
        .collect()
}

fn results(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|m| m["notice"]["kind"] == "peer_results")
        .collect()
}

#[tokio::test]
async fn bot_group_peer_requests_join_after_creator_and_silent_ask() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("已分派")).set_delay(Duration::from_millis(400));
        }
        if text.contains("已回答") || text.contains("未作答") {
            return sse(sse_chat("汇总完成"));
        }
        if text.contains("rq-") {
            return sse(sse_chat(if text.contains("实现登录") {
                "实现完成"
            } else if text.contains("静默") {
                "NO_REPLY"
            } else {
                "方案可行"
            }));
        }
        if text.contains("静默") {
            return sse(sse_tool_calls(&[(
                "quiet",
                "bot_group_ask",
                json!({"to":"测试","question":"静默检查"}),
            )]));
        }
        sse(assign())
    })
    .await;
    let root = room.send("重构登录模块").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows).len(), 2);
    assert_eq!(results(&rows).len(), 1);
    let wake = results(&rows)[0];
    assert_eq!(wake["author"]["kind"], "system");
    assert_eq!(wake["root_message_id"], root["id"]);
    assert_eq!(wake["turns"].as_array().unwrap().len(), 1);
    assert_eq!(wake["turns"][0]["reply"], "汇总完成");
    assert_eq!(wake["notice"]["request_ids"].as_array().unwrap().len(), 2);
    let snapshot = room
        .client
        .ok("bots/groups/read", room.params.clone())
        .await;
    assert_eq!(snapshot["group"]["latest"]["text"], "已分派");
    assert!(
        rows[0]["turns"][0]["completed_event_seq"].as_u64().unwrap()
            < wake["turns"][0]["snapshot_event_seq"].as_u64().unwrap()
    );
    for m in requests(&rows) {
        let r = &m["peer_request"];
        assert_eq!(m["id"], r["id"]);
        assert_eq!(m["author"]["bot_id"], room.members[0]["bot_id"]);
        assert_eq!(m["root_message_id"], root["id"]);
        assert_eq!(m["root_seq"], root["seq"]);
        assert!(m["mention_spans"].is_null());
        assert_eq!(r["delivered_in"], wake["id"]);
        assert_eq!(m["turns"][0]["bot_id"], r["to_bot_id"]);
        let (status, result) = if r["kind"] == "ask" {
            ("answered", "方案可行")
        } else {
            ("done", "实现完成")
        };
        assert_eq!(r["status"], status);
        assert_eq!(r["result"], result);
        assert!(wake["text"].as_str().unwrap().contains(result));
    }
    let calls = room.mock.received_requests().await.unwrap();
    assert_eq!(calls.len(), 5);
    for req in calls.iter().skip(1) {
        let (prompt, tool) = last_prompt(req);
        if !tool {
            eprintln!("群聊回合输入\n{prompt}\n");
            assert!(trigger(&prompt).contains("重构登录模块"));
        }
    }
    room.send("静默").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows)[2]["peer_request"]["status"], "unanswered");
    assert_eq!(results(&rows).len(), 2);
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_peer_roots_overlap_without_mixing_results() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("已分派"));
        }
        if text.contains("已完成") {
            return sse(sse_chat("已汇总"));
        }
        if text.contains("rq-") {
            return sse(sse_chat(if text.contains("注册页") {
                "注册修复"
            } else {
                "登录修复"
            }))
            .set_delay(Duration::from_millis(600));
        }
        sse(sse_tool_calls(&[(
            "task",
            "bot_group_handoff",
            json!({"to":"开发","task":"修复页面"}),
        )]))
    })
    .await;
    let login = room.send("修复登录页").await;
    room.wait(|rows| {
        requests(rows)
            .iter()
            .any(|r| r["turns"][0]["status"] == "running")
            || rows[0]["turns"][0]["status"] == "failed"
    })
    .await;
    let signup = room.send("@产品 修复注册页").await;
    let rows = room.settled().await;
    assert_eq!(results(&rows).len(), 2);
    for (root, yes, no) in [
        (login, "登录修复", "注册修复"),
        (signup, "注册修复", "登录修复"),
    ] {
        let wake = results(&rows)
            .into_iter()
            .find(|m| m["root_message_id"] == root["id"])
            .unwrap();
        let text = wake["text"].as_str().unwrap();
        assert!(text.contains(yes) && !text.contains(no), "{text}");
        let calls = room.mock.received_requests().await.unwrap();
        let prompts: Vec<_> = calls
            .iter()
            .map(|req| last_prompt(req).0)
            .filter(|p| trigger(p) == text)
            .collect();
        assert_eq!(prompts.len(), 1);
        assert!(!prompts[0].contains(no));
    }
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_peer_reports_native_cli_and_member_stop() {
    for native in [true, false] {
        let mut room = Room::new(move |req: &wiremock::Request| {
            let (prompt, tool) = last_prompt(req);
            let text = trigger(&prompt);
            if tool {
                return sse(sse_chat("已记录"));
            }
            if text.contains("受阻") && text.contains("已被用户停止") {
                return sse(sse_chat("等待决定"));
            }
            if text.contains("rq-") {
                if native && text.contains("实现登录") {
                    let (_, request) = text.split_once("请求 ID：").unwrap();
                    let (id, _) = request.split_once('）').unwrap();
                    let args = json!({"request_id":id,"status":"blocked","result":"缺少测试账号"});
                    return sse(sse_tool_calls(&[("report", "bot_group_report", args)]));
                }
                return sse(sse_chat("迟到回复")).set_delay(Duration::from_secs(4));
            }
            sse(assign())
        })
        .await;
        room.send("重构登录模块").await;
        let rows = room
            .wait(|rows| {
                let reqs = requests(rows);
                reqs.len() == 2
                    && reqs.iter().all(|m| {
                        m["turns"][0]["status"] == "running"
                            || m["peer_request"]["status"] == "blocked"
                    })
            })
            .await;
        let id = requests(&rows)
            .into_iter()
            .find(|m| m["peer_request"]["kind"] == "handoff")
            .unwrap()["id"]
            .as_str()
            .unwrap();
        if !native {
            let cmd = ["report", id, "--status", "blocked", "缺少测试账号"];
            assert!(
                room.cli(2, &cmd)
                    .await
                    .unwrap_err()
                    .contains("只能回报交给你的请求")
            );
            assert_eq!(room.cli(1, &cmd).await.unwrap()["status"], "blocked");
            assert!(room.cli(1, &cmd).await.unwrap_err().contains("请求已结束"));
            assert!(
                room.cli(1, &["ask", "开发", "问题"])
                    .await
                    .unwrap_err()
                    .contains("不能向自己提问或交办")
            );
            assert!(
                room.cli(1, &["handoff", "陌生人", "任务"])
                    .await
                    .unwrap_err()
                    .contains("对方不在本房间")
            );
        }
        let mut stop = room.params.clone();
        stop["bot_id"] = room.members[2]["bot_id"].clone();
        room.client.ok("bots/groups/stop", stop).await;
        let rows = room.settled().await;
        assert!(
            requests(&rows)
                .iter()
                .all(|m| m["peer_request"]["status"] == "blocked")
        );
        assert_eq!(results(&rows).len(), 1);
        let text = results(&rows)[0]["text"].as_str().unwrap();
        assert!(text.contains("缺少测试账号") && text.contains("已被用户停止"));
        assert!(
            room.cli(1, &["ask", "测试", "问题"])
                .await
                .unwrap_err()
                .contains("只能在群聊成员的回合中使用")
        );
        assert!(room.client.finish().await.success());
    }
}

#[tokio::test]
async fn bot_group_peer_stop_and_late_cli_report() {
    let mut room = Room::new(|_: &wiremock::Request| {
        sse(sse_chat("回合结束")).set_delay(Duration::from_secs(2))
    })
    .await;
    room.send("执行").await;
    room.wait(|rows| rows[0]["turns"][0]["status"] == "running")
        .await;
    let request = room.cli(0, &["handoff", "开发", "实现"]).await.unwrap();
    room.client
        .ok("bots/groups/stop", room.params.clone())
        .await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows)[0]["peer_request"]["status"], "canceled");
    room.send("@开发 记录结果").await;
    room.wait(|rows| rows.last().unwrap()["turns"][0]["status"] == "running")
        .await;
    room.cli(
        1,
        &[
            "report",
            request["request_id"].as_str().unwrap(),
            "迟到的结果",
        ],
    )
    .await
    .unwrap();
    let rows = room.settled().await;
    let r = &requests(&rows)[0]["peer_request"];
    assert_eq!(r["late"], true);
    assert_eq!(r["result"], "迟到的结果");
    assert_eq!(rows.len(), 3);
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_cli_ask_by_id_and_report_after_initiator_stop() {
    let mut room = Room::new(|_: &wiremock::Request| {
        sse(sse_chat("回合结束")).set_delay(Duration::from_secs(3))
    })
    .await;
    room.send("核查").await;
    room.wait(|rows| rows[0]["turns"][0]["status"] == "running")
        .await;
    let target = room.members[1]["bot_id"].as_str().unwrap();
    let request = room.cli(0, &["ask", target, "能否发布"]).await.unwrap();
    assert_eq!(request["status"], "open");
    room.wait(|rows| rows[1]["turns"][0]["status"] == "running")
        .await;
    let mut stop = room.params.clone();
    stop["bot_id"] = room.members[0]["bot_id"].clone();
    room.client.ok("bots/groups/stop", stop).await;
    let reported = room
        .cli(
            1,
            &[
                "report",
                request["request_id"].as_str().unwrap(),
                "可以发布",
            ],
        )
        .await
        .unwrap();
    assert_eq!(reported["status"], "answered");
    let rows = room.settled().await;
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[1]["peer_request"]["result"], "可以发布");
    assert!(rows[1]["peer_request"]["delivered_in"].is_null());
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_peer_rounds_and_relays_share_budget() {
    let rounds = std::sync::atomic::AtomicUsize::new(0);
    let mut room = Room::new(move |req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("等待结果"));
        }
        if text.contains("rq-") {
            return sse(sse_chat(&"验".repeat(4001)));
        }
        if text.contains("点名请你接力") {
            return sse(sse_chat("接力完成"));
        }
        let round = rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if round == 8 {
            return sse(sse_chat("@开发 请接力"));
        }
        sse(sse_tool_calls(&[(
            &format!("ask-{round}"),
            "bot_group_ask",
            json!({"to":"测试","question":format!("确认第{round}项")}),
        )]))
    })
    .await;
    let root = room.send("逐项核对").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows).len(), 8);
    assert_eq!(results(&rows).len(), 8);
    for (request, wake) in requests(&rows).into_iter().zip(results(&rows)) {
        assert_eq!(request["peer_request"]["delivered_in"], wake["id"]);
        assert_eq!(
            request["peer_request"]["result"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            4001
        );
        assert_eq!(wake["notice"]["request_ids"], json!([request["id"]]));
        let text = wake["text"].as_str().unwrap();
        let summary = text
            .lines()
            .find_map(|l| l.strip_prefix("- 提问 · 测试 · 已回答："))
            .unwrap();
        assert_eq!(summary.chars().count(), 4000);
        assert!(summary.ends_with("…（已截断）"));
    }
    assert_eq!(rows[17]["turns"][0]["status"], "held");
    assert_eq!(rows[18]["notice"]["state"], "paused");
    let mut params = room.params.clone();
    params["root_message_id"] = root["id"].clone();
    assert_eq!(
        room.client.ok("bots/groups/continue", params).await["resumed"],
        1
    );
    assert_eq!(room.settled().await[17]["turns"][0]["reply"], "接力完成");
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_budget_held_restart_continue_stop() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (text, _) = last_prompt(req);
        sse(sse_chat(if text.contains("以成员「开发」") {
            "@测试 请接力"
        } else {
            "@开发 请接力"
        }))
    })
    .await;
    let root = room.send("@开发 开始").await;
    let mut params = room.params.clone();
    params["root_message_id"] = root["id"].clone();
    for window in 1..=2 {
        let rows = room.settled().await;
        assert_eq!(
            room.mock.received_requests().await.unwrap().len(),
            1 + 16 * window
        );
        assert_eq!(
            rows.iter()
                .filter(|m| m["turns"][0]["status"] == "held")
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|m| m["notice"]["state"] == "paused")
                .count(),
            1
        );
        assert_eq!(
            rows.iter()
                .filter(|m| m["notice"]["state"] == "continued")
                .count(),
            window - 1
        );
        if window == 1 {
            assert!(room.client.finish().await.success());
            room.client = spawn_app_server(room.temp.path(), &room.home, room.temp.path());
            let resumed = room.client.ok("bots/groups/continue", params.clone()).await;
            assert_eq!(resumed["resumed"], 1);
        }
    }
    room.client
        .ok("bots/groups/stop", room.params.clone())
        .await;
    let rows = room.settled().await;
    assert_eq!(rows.last().unwrap()["notice"]["state"], "stopped");
    assert_eq!(rows[rows.len() - 2]["turns"][0]["status"], "interrupted");
    assert!(
        room.client
            .call("bots/groups/continue", params)
            .await
            .unwrap_err()["message"]
            .as_str()
            .unwrap()
            .contains("没有等待继续的接力")
    );
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_worktree_waiting_completion_cancel_and_deleted_thread() {
    for case in ["thread", "room", "cancel", "deleted", "unlinked"] {
        let mut room = Room::new(|req: &wiremock::Request| {
            let (prompt, tool) = last_prompt(req);
            let text = trigger(&prompt);
            if req.url.path().contains("/beta/") {
                if tool {
                    return sse(sse_chat("后台已完成"));
                }
                return sse(sse_tool_calls(&[(
                    "bash",
                    "bash",
                    json!({"command":"touch .worker-ready"}),
                )]));
            }
            if tool {
                return sse(sse_chat("已派出"));
            }
            if text.contains("bot_worktree_notification") {
                return sse(sse_chat(if text.contains("waiting_approval") {
                    "等待审批"
                } else {
                    "开发验收通过"
                }));
            }
            if text.contains("开发验收通过") {
                return sse(sse_chat("产品汇总"));
            }
            if text.contains("rq-") || text.contains("独立工作") {
                return sse(sse_tool_calls(&[(
                    "start",
                    "bot_worktree_start",
                    json!({"project":"sample","prompt":"执行工作","model":"beta/m1"}),
                )]));
            }
            sse(sse_tool_calls(&[(
                "task",
                "bot_group_handoff",
                json!({"to":"开发","task":"派发工作"}),
            )]))
        })
        .await;
        let repo = room.temp.path().join("sample");
        init_git_repo(&repo);
        room.client
            .ok(
                "bots/sync_projects",
                json!({"projects":[{"id":"sample","name":"sample","path":repo}]}),
            )
            .await;
        let main = room
            .client
            .ok(
                "bots/reset_home",
                json!({"bot_id":room.members[1]["bot_id"]}),
            )
            .await;
        let main_id = main["session"]["thread_id"].as_str().unwrap();
        let main_path = main["session"]["path"].as_str().unwrap();
        let main_before = std::fs::read(main_path).unwrap();
        if case != "room" {
            let sub = room
                .client
                .ok("bots/groups/create_thread", room.params.clone())
                .await;
            room.params["thread_id"] = sub["thread"]["id"].clone();
            room.members = sub["thread"]["members"].clone();
        }
        let root = room
            .send(if case == "unlinked" {
                "@开发 独立工作"
            } else {
                "重构登录模块"
            })
            .await;
        let rows = room
            .wait(|rows| {
                rows.iter().any(|m| {
                    m["notice"]["event"] == "waiting" && m["turns"][0]["status"] == "completed"
                })
            })
            .await;
        let waiting = rows.last().unwrap();
        let worker = waiting["notice"]["worker_session_id"].as_str().unwrap();
        assert_eq!(
            waiting["turns"][0]["session_id"],
            room.members[1]["session_id"]
        );
        if case == "unlinked" {
            assert!(waiting["notice"]["request_id"].is_null());
            assert!(waiting["root_message_id"].is_null());
        } else {
            let task = requests(&rows)[0];
            assert_eq!(
                task["peer_request"]["worktree_session_ids"],
                json!([worker])
            );
            assert_eq!(task["turns"][0]["status"], "completed");
            assert_eq!(task["peer_request"]["status"], "open");
            assert_eq!(waiting["notice"]["request_id"], task["id"]);
        }
        let EventKind::ApprovalRequested { approval_id, .. } =
            wait_thread_event(&mut room.client, worker, |e| {
                matches!(e, EventKind::ApprovalRequested { .. })
            })
            .await
        else {
            unreachable!()
        };
        match case {
            "cancel" => {
                room.client
                    .ok("bots/groups/stop", room.params.clone())
                    .await;
            }
            "deleted" => {
                room.client
                    .ok("bots/groups/delete_thread", room.params.clone())
                    .await;
            }
            _ => {}
        }
        let response = json!({"kind":"approval_response","approval_id":approval_id,"decision":ApprovalDecision::AllowOnce});
        room.client
            .ok("session/submit", json!({"thread_id":worker,"op":response}))
            .await;
        if case == "deleted" {
            let event = wait_thread_event(&mut room.client, main_id, |e| {
                matches!(e, EventKind::TurnCompleted { .. })
            })
            .await;
            assert!(
                format!("{event:?}").contains("[原群聊话题已删除或成员已移出，通知已回退至主对话]")
            );
        } else if case == "unlinked" {
            let after = room
                .wait(|rows| {
                    rows.iter().any(|m| {
                        m["notice"]["event"] == "completed"
                            && m["turns"][0]["status"] == "completed"
                    })
                })
                .await;
            assert_eq!(after.len(), 3);
            assert!(after[2]["root_message_id"].is_null());
            assert!(after[2]["notice"]["request_id"].is_null());
            assert_eq!(
                after[2]["turns"][0]["session_id"],
                room.members[1]["session_id"]
            );
        } else if case == "cancel" {
            let after = room
                .wait(|rows| requests(rows)[0]["peer_request"]["late"] == true)
                .await;
            assert_eq!(after.len(), rows.len());
            assert_eq!(requests(&after)[0]["peer_request"]["status"], "canceled");
            assert_eq!(requests(&after)[0]["peer_request"]["result"], "后台已完成");
        } else {
            room.wait(|rows| !results(rows).is_empty()).await;
            let after = room.settled().await;
            let completed = after
                .iter()
                .find(|m| m["notice"]["event"] == "completed")
                .unwrap();
            assert_eq!(completed["root_message_id"], root["id"]);
            assert_eq!(completed["notice"]["request_id"], requests(&rows)[0]["id"]);
            assert_eq!(
                completed["turns"][0]["session_id"],
                room.members[1]["session_id"]
            );
            assert_eq!(requests(&after)[0]["peer_request"]["status"], "done");
            assert_eq!(
                requests(&after)[0]["peer_request"]["result"],
                "开发验收通过"
            );
            assert_eq!(results(&after).len(), 1);
            assert_eq!(results(&after)[0]["turns"][0]["reply"], "产品汇总");
        }
        if case != "deleted" {
            assert_eq!(std::fs::read(main_path).unwrap(), main_before);
            assert!(
                !room
                    .client
                    .events
                    .iter()
                    .any(|e| e.event.thread_id.0 == main_id
                        && matches!(e.event.event, EventKind::TurnStarted { .. }))
            );
        }
        assert!(room.client.finish().await.success());
    }
}
