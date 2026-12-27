use super::*;
#[tokio::test]
async fn claude_multi_query_obeys_deployment_concurrency() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let observed = peak.clone();
    let router=Router::new().fallback(move |uri:Uri,Json(v):Json<Value>|{
 let active=active.clone();let observed=observed.clone();async move{
 assert_eq!(uri.path(),"/v1/messages");
 let n=active.fetch_add(1,Ordering::SeqCst)+1;observed.fetch_max(n,Ordering::SeqCst);
 tokio::time::sleep(std::time::Duration::from_millis(60)).await;
 active.fetch_sub(1,Ordering::SeqCst);
 let q=v["messages"][0]["content"].as_str().unwrap().lines().next().unwrap().split_whitespace().last().unwrap();
 Json(json!({"content":[{"type":"web_search_tool_result","content":[{"type":"web_search_result","title":q,"url":format!("https://example.org/{q}")}]}]}))
 }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    for limit in [1, 2] {
        peak.store(0, Ordering::SeqCst);
        let s = Server::start(&format!(
            "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: C\n   model_info: {{max_concurrency: {limit}}}\n   litellm_params: {{model: anthropic/claude-test, api_key: test, api_base: http://{addr}/v1}}\n"
        ));
        let answer=s.http.post(format!("{}/alpha/search",s.base)).bearer_auth("client").json(&json!({"model":"C","commands":{"search_query":[{"q":"first"},{"q":"second"},{"q":"third"}]}})).send().await.unwrap().json::<Value>().await.unwrap();
        assert_eq!(
            answer["results"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v["title"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
        assert_eq!(peak.load(Ordering::SeqCst), limit);
    }
    task.abort();
}
#[tokio::test]
async fn gemini_serializes_queries_when_only_one_slot_is_available() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move |uri:Uri,Json(v):Json<Value>|{
        let tx=tx.clone();
        async move {
            assert_eq!(uri.path(),"/v1beta/models/gemini-2:generateContent");
            let query=v["contents"][0]["parts"][0]["text"].as_str().unwrap().split_whitespace().last().unwrap().to_owned();
            tx.send(query.clone()).unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(30)).await;
            Json(json!({"candidates":[{"groundingMetadata":{"groundingChunks":[{"web":{"uri":format!("https://example.org/{query}"),"title":query}}]}}]}))
        }
    });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: G\n   model_info: {{max_concurrency: 1}}\n   litellm_params: {{model: gemini/gemini-2, api_key: keyG, api_base: http://{addr}/v1}}\n"
    ));
    let answer=s.http.post(format!("{}/alpha/search",s.base)).bearer_auth("client").json(&json!({"model":"G","settings":{"external_web_access":true},"commands":{"search_query":[{"q":"first"},{"q":"second"},{"q":"third"}]}})).send().await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(answer["results"].as_array().unwrap().len(), 3, "{answer}");
    for (i, q) in ["first", "second", "third"].into_iter().enumerate() {
        assert_eq!(rx.try_recv().unwrap(), q);
        assert_eq!(answer["results"][i]["title"], q);
    }
    assert!(rx.try_recv().is_err());
    task.abort();
}
use axum::{
    Json, Router,
    http::{HeaderMap, StatusCode, Uri},
    response::IntoResponse,
};

#[tokio::test]
async fn native_search_uses_only_confirmed_sources_and_separate_negative_cache() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let router=Router::new().fallback(move |uri:Uri,headers:HeaderMap,Json(v):Json<Value>|{
 let tx=tx.clone();async move{
 tx.send((uri.path().to_string(),headers,v)).unwrap();
 match uri.path(){
 "/v1/messages"=>Json(json!({"content":[{"type":"text","text":"https://invented.example/"},{"type":"web_search_tool_result","content":[{"type":"web_search_result","url":"https://example.org/rust","title":"Rust 语言","page_age":"2025-01-02T00:00:00"}]}]})).into_response(),
 "/v1beta/models/gemini-2:generateContent"=>Json(json!({"candidates":[{"groundingMetadata":{"groundingChunks":[{"web":{"uri":"file:///ignored"}},{"web":{"uri":"https://example.org/google","title":"Source"}}]}}]})).into_response(),
 _=>StatusCode::NOT_FOUND.into_response(),
 }
 }});
    let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: C\n   litellm_params: {{model: anthropic/claude-test, api_key: keyC, api_base: http://{addr}/v1}}\n - model_name: G\n   litellm_params: {{model: gemini/gemini-2, api_key: keyG, api_base: http://{addr}/v1}}\n"
    ));
    let call = |body: Value| {
        s.http
            .post(format!("{}/alpha/search", s.base))
            .bearer_auth("client")
            .json(&body)
            .send()
    };
    for _ in 0..2 {
        let result = call(json!({"model":"C","input":"unrelated"}))
            .await
            .unwrap()
            .json::<Value>()
            .await
            .unwrap();
        assert_eq!(result["results"], json!([]));
    }
    for path in ["/v1/messages", "/v1/alpha/search", "/v1/messages"] {
        assert_eq!(rx.try_recv().unwrap().0, path);
    }
    let result=call(json!({"model":"C","input":"conversation","commands":{"search_query":[{"q":"rust"},{"q":"语言"}],"weather":[{}]}})).await.unwrap().json::<Value>().await.unwrap();
    assert_eq!(result["results"].as_array().unwrap().len(), 1);
    let text = result["output"].as_str().unwrap();
    assert!(
        text.contains("Published: 2025-01-02;")
            && text.ends_with("\n\nweather")
            && !text.contains("invented")
    );
    for _ in 0..2 {
        let (path, h, v) = rx.try_recv().unwrap();
        assert_eq!(path, "/v1/messages");
        assert_eq!(h["x-api-key"], "keyC");
        assert_eq!(h["authorization"], "Bearer keyC");
        assert!(h["user-agent"].to_str().unwrap().starts_with("Mozilla/5.0"));
        assert_eq!(h["accept-language"], "zh-CN,zh;q=0.9,en;q=0.8");
        assert_eq!(h["accept"], "application/json");
        assert!(
            !h["user-agent"]
                .to_str()
                .unwrap()
                .to_ascii_lowercase()
                .contains("young-router")
        );
        assert_eq!(v["tools"][0]["type"], "web_search_20250305");
        assert!(!v.to_string().contains("conversation"));
    }
    let mut payload = json!({"model":"G","settings":{"external_web_access":"live"},"input":"private","commands":{"search_query":[{"q":"test"}]}});
    let result = call(payload.clone())
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
    assert_eq!(result["results"][0]["url"], "https://example.org/google");
    let (path, h, v) = rx.try_recv().unwrap();
    assert!(path.ends_with(":generateContent"));
    assert_eq!(h["x-goog-api-key"], "keyG");
    assert!(h["user-agent"].to_str().unwrap().starts_with("Mozilla/5.0"));
    assert_eq!(h["accept-language"], "zh-CN,zh;q=0.9,en;q=0.8");
    assert_eq!(h["accept"], "application/json");
    assert!(!v.to_string().contains("private"));
    payload["commands"]["search_query"][0]["recency"] = 5.into();
    assert_eq!(call(payload).await.unwrap().status(), 200);
    assert_eq!(rx.try_recv().unwrap().0, "/v1/alpha/search");
    assert!(rx.try_recv().is_err());
    let result = call(json!({"model":"Missing","commands":{"open":[{"ref_id":"missing-ref"}],"weather":[{}],"click":[{}],"sports":[]}}))
        .await.unwrap().json::<Value>().await.unwrap();
    let output = result["output"].as_str().unwrap();
    assert!(output.contains("引用 missing-ref 已失效"), "{result}");
    assert!(output.ends_with("click 没有执行（本端点不维护页面内的编号链接），请直接 open 目标 URL。\n\nweather 没有执行（本端点没有天气数据）。"), "{result}");
    task.abort();
}

#[tokio::test]
async fn search_refs_survive_across_threads_through_the_runtime_store() {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    let router=Router::new().fallback(|Json(v):Json<Value>|async move{
 if v["input"]=="docs" {Json(json!({"output":"docs","results":[{"ref_id":"turn17search0","url":"http://127.0.0.1/rejected"}]})).into_response()}else{StatusCode::NOT_FOUND.into_response()}
 });
    let task = tokio::spawn(async move { axum::serve(l, router).await.unwrap() });
    let s = Server::start(&format!(
        "general_settings: {{master_key: client}}\nmodel_list:\n - model_name: S\n   litellm_params: {{model: openai/demo, api_base: http://{addr}}}\n"
    ));
    let call = |v: Value| {
        s.http
            .post(format!("{}/alpha/search", s.base))
            .bearer_auth("client")
            .json(&v)
            .send()
    };
    assert_eq!(
        call(json!({"model":"S","thread_id":"one","input":"docs"}))
            .await
            .unwrap()
            .status(),
        200
    );
    let state = s
        .dir
        .path()
        .join(".litellm-runtime/web-search-references.json");
    assert!(!state.exists());
    assert_eq!(
        runtime_document(&state)["references"]["turn17search0"]["url"],
        "http://127.0.0.1/rejected"
    );
    for id in ["one", "two"] {
        let v = call(
            json!({"model":"S","thread_id":id,"commands":{"open":[{"ref_id":"turn17search0"}]}}),
        )
        .await
        .unwrap()
        .json::<Value>()
        .await
        .unwrap();
        assert!(
            v["output"]
                .as_str()
                .unwrap()
                .contains("打开失败：http://127.0.0.1/rejected"),
            "{v}"
        );
    }
    task.abort();
}
