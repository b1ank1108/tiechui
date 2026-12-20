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

fn chain(prompt: &str) -> &str {
    prompt
        .split_once("<quoted_room_history>\n")
        .unwrap()
        .1
        .split_once("\n未读目录\n")
        .unwrap()
        .0
}

fn trigger(prompt: &str) -> &str {
    let chain = chain(prompt);
    chain
        .rsplit_once(&format!("\n#{} ", trigger_seq(prompt)))
        .unwrap()
        .1
}

fn trigger_seq(prompt: &str) -> u64 {
    chain(prompt)
        .split_once("本次触发 #")
        .unwrap()
        .1
        .split_once('）')
        .unwrap()
        .0
        .parse()
        .unwrap()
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
            "room_post",
            json!({"intent":"handoff","to":"开发","text":"实现登录，参考 @测试 的建议"}),
        ),
        (
            "review",
            "room_post",
            json!({"intent":"ask","to":"测试","text":"复核登录方案"}),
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
        Self::with_opener_script(respond, None).await
    }

    async fn with_opener_script(
        respond: impl wiremock::Respond + 'static,
        script: Option<Value>,
    ) -> Self {
        let temp = TempDir::new().unwrap();
        let home = temp.path().join("profile");
        let mock = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(respond)
            .mount(&mock)
            .await;
        write_providers_and_config(&home, &mock.uri(), &mock.uri());
        let mut cmd = app_server_command(temp.path(), &home, temp.path());
        if let Some(script) = &script {
            let file = temp.path().join("runtime.json");
            std::fs::write(&file, script.to_string()).unwrap();
            cmd.env("CHUI_FAKE_RUNTIME_SCRIPT", file);
        }
        let mut client = Client::spawn(cmd);
        let mut ids = Vec::new();
        for name in ["产品", "开发", "测试"] {
            let mut params = json!({"name":name,"permission_mode":"yolo"});
            if script.is_some() && ids.is_empty() {
                params["runtime"] = json!("fake");
                params["model"] = json!("fake-small");
            }
            let bot = client.ok("bots/create", params).await;
            ids.push(bot["id"].clone());
        }
        let group = client
            .ok(
                "bots/groups/create",
                json!({"name":"登录重构","resident_seat_ids":ids}),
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
        .filter(|m| matches!(m["intent"].as_str(), Some("ask" | "handoff")))
        .collect()
}

fn results(rows: &[Value]) -> Vec<&Value> {
    rows.iter()
        .filter(|m| m["notice"]["kind"] == "peer_results")
        .collect()
}

#[tokio::test]
async fn seat_native_batch_forks_the_caller_and_wakes_each_seat() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        if tool {
            return sse(sse_chat("已分派"));
        }
        if trigger_seq(&prompt) == 1 {
            return sse(sse_tool_calls(&[(
                "batch",
                "room_seat",
                json!({"from":"产品","briefs":["检查登录","检查注册","检查退出"]}),
            )]));
        }
        sse(sse_chat("核对完毕"))
    })
    .await;
    let root = room.send("分头核对").await;
    let rows = room.settled().await;
    let handoffs = requests(&rows);
    assert_eq!(handoffs.len(), 3, "{rows:#?}");
    for (row, (name, brief)) in handoffs.into_iter().zip([
        ("产品-1", "检查登录"),
        ("产品-2", "检查注册"),
        ("产品-3", "检查退出"),
    ]) {
        assert_eq!(row["author"]["seat_id"], room.members[0]["seat_id"]);
        assert_eq!(row["root_message_id"], root["id"]);
        assert_eq!(row["intent"], "handoff");
        assert_eq!(row["text"], brief);
        assert_eq!(row["turns"].as_array().unwrap().len(), 1);
        let turn = &row["turns"][0];
        assert_eq!(turn["seat_id"], row["to"]);
        assert_eq!(turn["seat_name"], name);
        assert_eq!(turn["reply"], "核对完毕");
    }
    assert_eq!(results(&rows).len(), 1);
    let denied = room
        .cli(
            0,
            &["seat", "--from", "产品", "--brief", "甲", "--brief", "乙"],
        )
        .await
        .unwrap_err();
    assert!(denied.contains("只能在群聊成员的回合中使用"), "{denied}");
    assert!(room.client.finish().await.success());
}

#[cfg(feature = "fake-runtime")]
#[tokio::test]
async fn seat_cli_cold_starts_in_its_own_directory_without_bot_context() {
    let command = format!(
        r#""{}" bot group seat --name 验收 --brief 核对清单 --runtime chui --model alpha/m1 --permission-mode yolo"#,
        env!("CARGO_BIN_EXE_chui")
    );
    let script = json!({"turns":[
        {"steps":[{"op":"command","command":command,"exec":true},{"op":"text","text":"已交办"}]},
        {"steps":[{"op":"text","text":"已汇总"}]}
    ]});
    let mut room = Room::with_opener_script(sse(sse_chat("验收通过")), Some(script)).await;
    let bots = room.client.ok("bots/list", json!({})).await;
    for bot in bots.as_array().unwrap() {
        let path = Path::new(bot["path"].as_str().unwrap());
        std::fs::write(path.join("SOUL.md"), "RESIDENT_SOUL_MARKER").unwrap();
        std::fs::write(path.join("MEMORY.md"), "RESIDENT_MEMORY_MARKER").unwrap();
    }
    let root = room.send("请安排验收").await;
    let rows = room.settled().await;
    let handoffs = requests(&rows);
    assert_eq!(handoffs.len(), 1, "{rows:#?}");
    let row = handoffs[0];
    assert_eq!(row["author"]["seat_id"], room.members[0]["seat_id"]);
    assert_eq!(row["root_message_id"], root["id"]);
    assert_eq!(row["intent"], "handoff");
    assert_eq!(row["text"], "核对清单");
    let turn = &row["turns"][0];
    assert_eq!(turn["seat_name"], "验收");
    assert_eq!(turn["seat_id"], row["to"]);
    assert_eq!(turn["reply"], "验收通过");
    let read = room
        .client
        .ok("bots/groups/read", room.params.clone())
        .await;
    let cwd = room
        .home
        .join("bot-groups")
        .join(read["group"]["slug"].as_str().unwrap())
        .join("seats")
        .join(turn["seat_id"].as_str().unwrap());
    let session = Path::new(turn["session_path"].as_str().unwrap());
    assert!(cwd.is_dir());
    assert_eq!(tiechui_session::read_header(session).unwrap().cwd, cwd);
    let calls = room.mock.received_requests().await.unwrap();
    assert_eq!(calls.len(), 1);
    let body = std::str::from_utf8(&calls[0].body).unwrap();
    assert!(body.contains("以成员「验收」"));
    assert!(!body.contains("RESIDENT_SOUL_MARKER"));
    assert!(!body.contains("RESIDENT_MEMORY_MARKER"));
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn seat_cold_member_can_fork_itself_without_bot_tools() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        if !tool && trigger_seq(&prompt) == 1 {
            return sse(sse_tool_calls(&[(
                "fork",
                "room_seat",
                json!({"from":"临时","brief":"复核"}),
            )]));
        }
        sse(sse_chat("已完成"))
    })
    .await;
    let opened = room
        .client
        .ok(
            "bots/groups/open_seat",
            json!({
                "group_id":room.params["group_id"],"kind":"cold","name":"临时","brief":"核查"
            }),
        )
        .await;
    let rows = room.settled().await;
    let handoffs = requests(&rows);
    assert_eq!(handoffs.len(), 2, "{rows:#?}");
    assert_eq!(handoffs[1]["author"]["seat_id"], opened["seat_ids"][0]);
    assert_eq!(handoffs[1]["turns"][0]["seat_name"], "临时-1");
    assert_eq!(handoffs[1]["turns"][0]["reply"], "已完成");
    for request in room.mock.received_requests().await.unwrap() {
        let body: Value = serde_json::from_slice(&request.body).unwrap();
        let tools = body["tools"].as_array().unwrap();
        assert!(tools.iter().any(|t| t["function"]["name"] == "room_seat"));
        assert!(
            tools
                .iter()
                .all(|t| !t["function"]["name"].as_str().unwrap().starts_with("bot_"))
        );
    }
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn seat_forked_member_cannot_dispatch_worktrees() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        if !tool && prompt.contains("FORK_WT_CHECK") {
            let cmd = format!(
                r#""{}" bot worktree start demo hi 2>&1 || true"#,
                env!("CARGO_BIN_EXE_chui")
            );
            return sse(sse_tool_calls(&[(
                "try_wt",
                "bash",
                json!({"command": cmd}),
            )]));
        }
        if tool {
            let payload: Value = serde_json::from_slice(&req.body).unwrap();
            let out = payload["messages"].as_array().unwrap().last().unwrap()["content"]
                .as_str()
                .unwrap_or("");
            return sse(sse_chat(&format!("CLI_OUT:{out}")));
        }
        sse(sse_chat("源答复"))
    })
    .await;
    room.send("请准备分叉").await;
    let _ = room.settled().await;
    let _ = room
        .client
        .ok(
            "bots/groups/open_seat",
            json!({
                "group_id": room.params["group_id"],
                "kind": "fork",
                "from_seat_id": room.members[0]["seat_id"],
                "brief": "FORK_WT_CHECK",
            }),
        )
        .await;
    let rows = room.settled().await;
    let handoff = requests(&rows).pop().unwrap();
    let reply = handoff["turns"][0]["reply"].as_str().unwrap_or("");
    assert!(
        reply.contains("派生席不能派发会话 Worktree"),
        "expected worktree rejection, got: {reply}"
    );
    let fork_reqs: Vec<Value> = room
        .mock
        .received_requests()
        .await
        .unwrap()
        .into_iter()
        .map(|r| serde_json::from_slice::<Value>(&r.body).unwrap())
        .filter(|b| b.to_string().contains("FORK_WT_CHECK"))
        .collect();
    assert!(!fork_reqs.is_empty());
    for body in fork_reqs {
        let tools = body["tools"].as_array().unwrap();
        assert!(
            tools.iter().all(|t| !t["function"]["name"]
                .as_str()
                .unwrap()
                .starts_with("bot_worktree_")),
            "forked seat must not expose bot_worktree_* tools: {tools:?}"
        );
    }
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_room_read_scopes_all_three_modes_to_the_active_thread() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        if tool {
            return sse(sse_chat("已核对")).set_delay(Duration::from_secs(3));
        }
        if prompt.contains("拉取全文") {
            return sse(sse_tool_calls(&[
                ("pick", "room_read", json!({"seqs":[1, 3]})),
                ("chain", "room_read", json!({"ancestors_of":3})),
                ("after", "room_read", json!({"since":1})),
                ("other", "room_read", json!({"seqs":[4]})),
                (
                    "override",
                    "room_read",
                    json!({"seqs":[1], "thread_id":"other"}),
                ),
                ("mixed", "room_read", json!({"seqs":[1],"since":1})),
            ]));
        }
        sse(sse_chat(if prompt.contains("子话题正文") {
            "成员全文"
        } else {
            "主房间私有"
        }))
    })
    .await;
    for text in ["主房间第一条", "主房间第二条"] {
        room.send(text).await;
        room.settled().await;
    }
    let sub = room
        .client
        .ok("bots/groups/create_thread", room.params.clone())
        .await;
    room.params["thread_id"] = sub["thread"]["id"].clone();
    room.members = sub["thread"]["members"].clone();
    room.send("子话题正文\n第二行").await;
    room.settled().await;
    room.send("拉取全文 #2").await;
    room.wait(|rows| rows[1]["turns"][0]["status"] == "running")
        .await;
    let selected = room.cli(0, &["read", "--seqs", "1,3"]).await.unwrap();
    let chain = room.cli(0, &["read", "--ancestors-of", "3"]).await.unwrap();
    let after = room.cli(0, &["read", "--since", "1"]).await.unwrap();
    assert!(
        room.cli(0, &["read", "--seqs", "4"])
            .await
            .unwrap_err()
            .contains("本房间")
    );
    assert!(
        room.cli(0, &["read", "--since", "1", "--seqs", "1"])
            .await
            .is_err()
    );
    room.settled().await;
    let calls = room.mock.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&calls.last().unwrap().body).unwrap();
    let output = |id: &str| {
        body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["tool_call_id"] == id)
            .unwrap()["content"]
            .as_str()
            .unwrap()
    };
    for (id, cli, expected) in [
        (
            "pick",
            selected,
            "#1 用户 子话题正文\n第二行\n#3 用户 拉取全文 #2\n",
        ),
        (
            "chain",
            chain,
            "#1 用户 子话题正文\n第二行\n#2 产品 成员全文\n#3 用户 拉取全文 #2\n",
        ),
        ("after", after, "#2 产品 成员全文\n#3 用户 拉取全文 #2\n"),
    ] {
        let expected = format!("<quoted_room_history>\n{expected}</quoted_room_history>");
        assert_eq!(cli["history"], expected);
        assert_eq!(output(id), expected);
    }
    assert!(output("other").contains("本房间"));
    for id in ["other", "override", "mixed"] {
        assert!(!output(id).contains("主房间私有"));
        assert!(!output(id).contains("<quoted_room_history>"));
    }
    assert!(
        room.cli(0, &["read", "--since", "0"])
            .await
            .unwrap_err()
            .contains("只能在群聊成员的回合中使用")
    );
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_requests_join_after_creator_and_silent_ask() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("已分派")).set_delay(Duration::from_millis(400));
        }
        if text.contains("已回答") || text.contains("未作答") {
            return sse(sse_chat("汇总完成"));
        }
        if text.contains("[ask]") || text.contains("[handoff]") {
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
                "room_post",
                json!({"intent":"ask","to":"测试","text":"静默检查"}),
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
        let r = &m["request_view"];
        assert_eq!(m["refs"], json!([root["seq"]]));
        assert_eq!(m["author"]["seat_id"], room.members[0]["seat_id"]);
        assert_eq!(m["root_message_id"], root["id"]);
        assert_eq!(m["root_seq"], root["seq"]);
        assert!(m["mention_spans"].is_null());
        assert!(
            wake["notice"]["request_ids"]
                .as_array()
                .unwrap()
                .contains(&m["id"])
        );
        assert!(
            wake["refs"]
                .as_array()
                .unwrap()
                .contains(&m["turns"][0]["seq"])
        );
        assert_eq!(m["turns"][0]["refs"], json!([m["seq"]]));
        assert_eq!(m["turns"][0]["seat_id"], m["to"]);
        let (status, result) = if m["intent"] == "ask" {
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
            assert!(chain(&prompt).contains("重构登录模块"));
        }
    }
    room.send("静默").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows)[2]["request_view"]["status"], "unanswered");
    assert!(requests(&rows)[2]["turns"][0]["seq"].is_null());
    assert_eq!(results(&rows).len(), 2);
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_roots_overlap_without_mixing_results() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("已分派"));
        }
        if text.contains("已完成") {
            return sse(sse_chat("已汇总"));
        }
        if text.contains("[handoff]") {
            return sse(sse_chat(if chain(&prompt).contains("注册页") {
                "注册修复"
            } else {
                "登录修复"
            }))
            .set_delay(Duration::from_millis(600));
        }
        sse(sse_tool_calls(&[(
            "task",
            "room_post",
            json!({"intent":"handoff","to":"开发","text":"修复页面"}),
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
            .filter(|p| trigger(p) == format!("系统 {text}"))
            .collect();
        assert_eq!(prompts.len(), 1);
        assert!(!chain(&prompts[0]).contains(no));
    }
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_blocked_via_native_cli_and_member_stop() {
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
            if text.contains("[handoff]") || text.contains("[ask]") {
                if native && text.contains("实现登录") {
                    let seq = trigger_seq(&prompt);
                    let args = json!({"refs":[seq],"intent":"blocked","text":"缺少测试账号"});
                    return sse(sse_tool_calls(&[("report", "room_post", args)]));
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
                            || m["request_view"]["status"] == "blocked"
                    })
            })
            .await;
        let seq = requests(&rows)
            .into_iter()
            .find(|m| m["intent"] == "handoff")
            .unwrap()["seq"]
            .to_string();
        if !native {
            let cmd = [
                "post",
                "缺少测试账号",
                "--refs",
                &seq,
                "--intent",
                "blocked",
            ];
            assert!(
                room.cli(2, &cmd)
                    .await
                    .unwrap_err()
                    .contains("只能回报交给你的请求")
            );
            assert_eq!(room.cli(1, &cmd).await.unwrap()["status"], "blocked");
            assert!(room.cli(1, &cmd).await.unwrap_err().contains("请求已结束"));
            assert!(
                room.cli(1, &["post", "问题", "--intent", "ask", "--to", "开发"])
                    .await
                    .unwrap_err()
                    .contains("不能向自己提问或交办")
            );
            assert!(
                room.cli(
                    1,
                    &["post", "任务", "--intent", "handoff", "--to", "陌生人"]
                )
                .await
                .unwrap_err()
                .contains("对方不在本房间")
            );
        }
        let mut stop = room.params.clone();
        stop["seat_id"] = room.members[2]["seat_id"].clone();
        room.client.ok("bots/groups/stop", stop).await;
        let rows = room.settled().await;
        assert!(
            requests(&rows)
                .iter()
                .all(|m| m["request_view"]["status"] == "blocked")
        );
        assert_eq!(results(&rows).len(), 1);
        let text = results(&rows)[0]["text"].as_str().unwrap();
        assert!(text.contains("缺少测试账号") && text.contains("已被用户停止"));
        assert!(
            room.cli(1, &["post", "问题", "--intent", "ask", "--to", "测试"])
                .await
                .unwrap_err()
                .contains("只能在群聊成员的回合中使用")
        );
        assert!(room.client.finish().await.success());
    }
}

#[tokio::test]
async fn bot_group_explicit_results_outlive_turn_replies_and_subsequent_stops() {
    let mut room = Room::new(|req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        if tool {
            return sse(sse_chat("回合结束时的普通发言"));
        }
        let text = trigger(&prompt);
        if text.starts_with("系统 ") {
            return sse(sse_chat("结果已汇总"));
        }
        if text.contains("[ask]") || text.contains("[handoff]") {
            let (intent, result) = if text.contains("[ask]") {
                ("blocked", "缺少设计稿")
            } else {
                ("done", "登录已实现")
            };
            return sse(sse_tool_calls(&[(
                "report",
                "room_post",
                json!({"intent":intent, "refs":[trigger_seq(&prompt)], "text":result}),
            )]));
        }
        sse(assign())
    })
    .await;
    room.send("重构登录模块").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows).len(), 2);
    assert_eq!(results(&rows).len(), 1);
    let summary = results(&rows)[0];
    assert_eq!(summary["turns"][0]["reply"], "结果已汇总");
    assert_eq!(summary["refs"].as_array().unwrap().len(), 2);
    for request in requests(&rows) {
        let (status, text) = if request["intent"] == "ask" {
            ("blocked", "缺少设计稿")
        } else {
            ("done", "登录已实现")
        };
        assert_eq!(
            request["request_view"],
            json!({"status":status,"result":text})
        );
        let report = rows.iter().find(|r| r["intent"] == status).unwrap();
        assert_eq!(report["author"]["seat_id"], request["to"]);
        assert_eq!(report["refs"], json!([request["seq"]]));
        assert!(summary["refs"].as_array().unwrap().contains(&report["seq"]));
        assert!(report["turns"].as_array().unwrap().is_empty());
    }
    let stopped = room
        .client
        .ok("bots/groups/stop", room.params.clone())
        .await;
    let last = summary["turns"][0]["seq"].as_u64().unwrap();
    assert!(
        stopped["members"]
            .as_array()
            .unwrap()
            .iter()
            .all(|m| m["stopped_through_seq"].as_u64().unwrap() >= last)
    );
    let after = room.settled().await;
    assert_eq!(requests(&after), requests(&rows));
    assert_eq!(results(&after).len(), 1);
    let log = std::fs::read_to_string(
        Path::new(stopped["path"].as_str().unwrap()).join("messages.jsonl"),
    )
    .unwrap();
    assert!(!log.contains("request_view"));
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_stop_and_late_cli_report() {
    let mut room = Room::new(|_: &wiremock::Request| {
        sse(sse_chat("回合结束")).set_delay(Duration::from_secs(2))
    })
    .await;
    room.send("执行").await;
    room.wait(|rows| rows[0]["turns"][0]["status"] == "running")
        .await;
    let request = room
        .cli(0, &["post", "实现", "--intent", "handoff", "--to", "开发"])
        .await
        .unwrap();
    let ask = room
        .cli(0, &["post", "核对", "--intent", "ask", "--to", "测试"])
        .await
        .unwrap();
    room.wait(|rows| {
        rows[1]["turns"][0]["status"] == "running" && rows[2]["turns"][0]["status"] == "running"
    })
    .await;
    room.client
        .ok("bots/groups/stop", room.params.clone())
        .await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows)[0]["request_view"]["status"], "canceled");
    assert_eq!(requests(&rows)[1]["seq"], ask["seq"]);
    assert_eq!(requests(&rows)[1]["request_view"]["status"], "canceled");
    room.send("@开发 记录结果").await;
    room.wait(|rows| rows.last().unwrap()["turns"][0]["status"] == "running")
        .await;
    room.cli(
        1,
        &[
            "post",
            "迟到的结果",
            "--intent",
            "done",
            "--refs",
            &request["seq"].to_string(),
        ],
    )
    .await
    .unwrap();
    let rows = room.settled().await;
    let r = &requests(&rows)[0]["request_view"];
    assert_eq!(r["status"], "canceled");
    assert_eq!(r["late"], true);
    assert_eq!(r["result"], "迟到的结果");
    assert_eq!(rows.len(), 5);
    assert_eq!(rows[4]["intent"], "done");
    assert_eq!(rows[4]["refs"], json!([request["seq"]]));
    assert!(results(&rows).is_empty());
    room.client
        .ok("bots/groups/stop", room.params.clone())
        .await;
    assert!(room.client.finish().await.success());
    room.client = spawn_app_server(room.temp.path(), &room.home, room.temp.path());
    let reloaded = room.settled().await;
    assert_eq!(reloaded[1]["request_view"], *r);
    let mut retry = room.params.clone();
    retry["operation_id"] = reloaded[1]["turns"][0]["operation_id"].clone();
    let retried = room.client.ok("bots/groups/retry_turn", retry).await;
    assert_eq!(retried["message"]["request_view"]["status"], "open");
    let finished = room.settled().await;
    assert_eq!(
        finished[1]["request_view"],
        json!({"status":"done","result":"回合结束"})
    );
    assert_eq!(finished[2]["request_view"]["status"], "canceled");
    assert!(results(&finished).is_empty());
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
    let target = room.members[1]["seat_id"].as_str().unwrap();
    let request = room
        .cli(0, &["post", "能否发布", "--intent", "ask", "--to", target])
        .await
        .unwrap();
    assert_eq!(request["status"], "open");
    room.wait(|rows| rows[1]["turns"][0]["status"] == "running")
        .await;
    let mut stop = room.params.clone();
    stop["seat_id"] = room.members[0]["seat_id"].clone();
    room.client.ok("bots/groups/stop", stop).await;
    let reported = room
        .cli(
            1,
            &[
                "post",
                "可以发布",
                "--intent",
                "done",
                "--refs",
                &request["seq"].to_string(),
            ],
        )
        .await
        .unwrap();
    assert_eq!(reported["status"], "answered");
    let rows = room.settled().await;
    assert_eq!(rows.len(), 3);
    assert_eq!(rows[1]["request_view"]["status"], "answered");
    assert_eq!(rows[1]["request_view"]["result"], "可以发布");
    assert_eq!(rows[2]["refs"], json!([request["seq"]]));
    assert!(results(&rows).is_empty());
    assert!(room.client.finish().await.success());
}

#[tokio::test]
async fn bot_group_request_rounds_and_relays_share_budget() {
    let rounds = std::sync::atomic::AtomicUsize::new(0);
    let mut room = Room::new(move |req: &wiremock::Request| {
        let (prompt, tool) = last_prompt(req);
        let text = trigger(&prompt);
        if tool {
            return sse(sse_chat("等待结果"));
        }
        if text.contains("[ask]") {
            return sse(sse_chat(&"验".repeat(4001)));
        }
        if text.contains("点名 开发") {
            return sse(sse_chat("接力完成"));
        }
        let round = rounds.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if round == 8 {
            return sse(sse_chat("@开发 请接力"));
        }
        sse(sse_tool_calls(&[(
            &format!("ask-{round}"),
            "room_post",
            json!({"intent":"ask","to":"测试","text":format!("确认第{round}项")}),
        )]))
    })
    .await;
    let root = room.send("逐项核对").await;
    let rows = room.settled().await;
    assert_eq!(requests(&rows).len(), 8);
    assert_eq!(results(&rows).len(), 8);
    for (request, wake) in requests(&rows).into_iter().zip(results(&rows)) {
        assert_eq!(wake["refs"], json!([request["turns"][0]["seq"]]));
        assert_eq!(
            request["request_view"]["result"]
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
            if req.url.path().contains("/beta/") {
                if prompt.contains("追加独立工作") {
                    return sse(sse_chat("第二次工作完成"));
                }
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
            let text = trigger(&prompt);
            if text.contains("bot_worktree_notification") {
                return sse(sse_chat(if text.contains("waiting_approval") {
                    "等待审批"
                } else if text.contains("第二次工作完成") {
                    "追加验收通过"
                } else {
                    "开发验收通过"
                }));
            }
            if text.contains("开发验收通过") {
                return sse(sse_chat("产品汇总"));
            }
            if text.contains("[handoff]") || text.contains("独立工作") {
                return sse(sse_tool_calls(&[(
                    "start",
                    "bot_worktree_start",
                    json!({"project":"sample","prompt":"执行工作","model":"beta/m1"}),
                )]));
            }
            sse(sse_tool_calls(&[(
                "task",
                "room_post",
                json!({"intent":"handoff","to":"开发","text":"派发工作"}),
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
                json!({"bot_id":room.members[1]["seat_id"]}),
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
            assert_eq!(task["worktree_session_ids"], json!([worker]));
            assert_eq!(task["turns"][0]["status"], "completed");
            assert_eq!(task["request_view"]["status"], "open");
            assert_eq!(waiting["refs"], json!([task["seq"]]));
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
                .wait(|rows| requests(rows)[0]["request_view"]["late"] == true)
                .await;
            assert_eq!(after.len(), rows.len() + 1);
            let late = after.last().unwrap();
            assert_eq!(late["refs"], json!([requests(&after)[0]["seq"]]));
            assert_eq!(late["turns"], json!([]));
            assert!(results(&after).is_empty());
            assert_eq!(requests(&after)[0]["request_view"]["status"], "canceled");
            assert_eq!(requests(&after)[0]["request_view"]["result"], "后台已完成");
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
            assert_eq!(completed["refs"], json!([requests(&after)[0]["seq"]]));
            assert_eq!(
                results(&after)[0]["refs"],
                json!([completed["turns"][0]["seq"]])
            );
            assert_eq!(requests(&after)[0]["request_view"]["status"], "done");
            assert_eq!(
                requests(&after)[0]["request_view"]["result"],
                "开发验收通过"
            );
            assert_eq!(results(&after).len(), 1);
            assert_eq!(results(&after)[0]["turns"][0]["reply"], "产品汇总");
            if case == "room" {
                let sessions = room.client.ok("session/list", json!({"cwd":repo})).await;
                let session = sessions
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|s| s["thread_id"] == worker)
                    .unwrap();
                room.client
                    .ok("session/open", json!({"path":session["path"]}))
                    .await;
                room.client
                    .ok(
                        "session/submit",
                        json!({"thread_id":worker, "op":user_input("追加独立工作")}),
                    )
                    .await;
                let later = room
                    .wait(|rows| rows.last().unwrap()["turns"][0]["reply"] == "追加验收通过")
                    .await;
                assert_eq!(
                    requests(&later)[0]["request_view"]["result"],
                    "开发验收通过"
                );
                assert!(later.last().unwrap()["notice"]["request_id"].is_null());
                assert_eq!(results(&later).len(), 1);
            }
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
