//! Testes da conexão com bancos (Open Finance pela Pluggy).
//! A Pluggy é trocada por um servidor falso local que imita as rotas usadas, com dados como os do sandbox.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Body;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, Request, StatusCode};
use axum::routing::{get, post};
use hmac::{Hmac, KeyInit, Mac};
use http_body_util::BodyExt;
use myapp_backend::identity::Provider;
use myapp_backend::limit::Limits;
use myapp_backend::pluggy::{Pluggy, PluggyConfig};
use myapp_backend::{AppState, app};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::PgPool;
use tower::ServiceExt;

const API_KEY: &str = "chave-teste";
const SECRET: &str = "whsec_teste";

// ---------------------------------------------------------------------------------------------
// Pluggy falsa
// ---------------------------------------------------------------------------------------------

#[derive(Default)]
struct Fake {
    auth_calls: AtomicUsize,
    connect_bodies: Mutex<Vec<Value>>,
    /// item id -> clientUserId
    items: Mutex<HashMap<String, String>>,
    deleted: Mutex<Vec<String>>,
    /// account id -> transações
    transactions: Mutex<HashMap<String, Vec<Value>>>,
    transaction_requests: Mutex<Vec<HashMap<String, String>>>,
    /// Saldo do cofrinho "Emergências" na conta corrente. `None`: conta sem cofrinho.
    reserve: Mutex<Option<f64>>,
    investments: Mutex<Vec<Value>>,
}

type Shared = Arc<Fake>;

fn authorized(headers: &HeaderMap) -> Result<(), (StatusCode, axum::Json<Value>)> {
    match headers.get("x-api-key").and_then(|value| value.to_str().ok()) {
        Some(API_KEY) => Ok(()),
        _ => Err((StatusCode::UNAUTHORIZED, axum::Json(json!({ "message": "invalid api key" })))),
    }
}

type Reply = Result<axum::Json<Value>, (StatusCode, axum::Json<Value>)>;

async fn fake_auth(State(fake): State<Shared>, axum::Json(body): axum::Json<Value>) -> Reply {
    fake.auth_calls.fetch_add(1, Ordering::SeqCst);
    if body == json!({ "clientId": "id-teste", "clientSecret": "segredo-teste" }) {
        Ok(axum::Json(json!({ "apiKey": API_KEY })))
    } else {
        Err((StatusCode::UNAUTHORIZED, axum::Json(json!({ "message": "bad credentials" }))))
    }
}

async fn fake_connect_token(
    State(fake): State<Shared>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Reply {
    authorized(&headers)?;
    fake.connect_bodies.lock().unwrap().push(body);
    Ok(axum::Json(json!({ "accessToken": "token-do-widget" })))
}

async fn fake_item(State(fake): State<Shared>, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    authorized(&headers)?;
    let owner = fake.items.lock().unwrap().get(&id).cloned();
    match owner {
        Some(owner) => Ok(axum::Json(json!({
            "id": id, "clientUserId": owner, "status": "UPDATED", "executionStatus": "SUCCESS",
            "connector": { "id": 2, "name": "Pluggy Bank", "isSandbox": true }
        }))),
        None => Err((StatusCode::NOT_FOUND, axum::Json(json!({ "message": "item not found" })))),
    }
}

async fn fake_delete_item(State(fake): State<Shared>, headers: HeaderMap, Path(id): Path<String>) -> Reply {
    authorized(&headers)?;
    fake.items.lock().unwrap().remove(&id);
    fake.deleted.lock().unwrap().push(id.clone());
    Ok(axum::Json(json!({ "id": id })))
}

async fn fake_accounts(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Reply {
    authorized(&headers)?;
    let item = query.get("itemId").cloned().unwrap_or_default();
    if item == "item-vazio" {
        return Ok(axum::Json(json!({ "page": 1, "total": 0, "totalPages": 0, "results": [] })));
    }
    let reserves = match *fake.reserve.lock().unwrap() {
        Some(amount) => json!([
            { "name": "Cofrinho da virada", "identification": "r-virada", "availableAmounts": [{ "amount": 50.0 }] },
            { "name": "Emergências", "identification": "r-emerg", "availableAmounts": [{ "amount": amount }] },
        ]),
        None => Value::Null,
    };
    Ok(axum::Json(json!({
        "page": 1, "total": 2, "totalPages": 1,
        "results": [
            { "id": format!("{item}-conta"), "type": "BANK", "subtype": "CHECKING_ACCOUNT", "name": "Banco Teste",
              "balance": 100.0, "bankData": { "reservedBalances": reserves } },
            { "id": format!("{item}-cartao"), "type": "CREDIT", "subtype": "CREDIT_CARD", "name": "Banco Teste", "balance": 50.0 },
        ]
    })))
}

async fn fake_investments(State(fake): State<Shared>, headers: HeaderMap) -> Reply {
    authorized(&headers)?;
    Ok(axum::Json(json!({ "page": 1, "total": 0, "totalPages": 1, "results": *fake.investments.lock().unwrap() })))
}

/// Duas transações por página, com cursor `after` igual à posição, como o `/v2/transactions`.
async fn fake_transactions(
    State(fake): State<Shared>,
    headers: HeaderMap,
    Query(query): Query<HashMap<String, String>>,
) -> Reply {
    authorized(&headers)?;
    fake.transaction_requests.lock().unwrap().push(query.clone());
    let account = query.get("accountId").cloned().unwrap_or_default();
    let all = fake.transactions.lock().unwrap().get(&account).cloned().unwrap_or_default();
    // Cursor como o real: termina em "==" e vem codificado no `next`. Cursor mal codificado dá 400.
    let start: usize = match query.get("after") {
        None => 0,
        Some(after) => match after.strip_prefix('c').and_then(|a| a.strip_suffix("==")).and_then(|a| a.parse().ok()) {
            Some(start) => start,
            None => return Err((StatusCode::BAD_REQUEST, axum::Json(json!({ "code": "INVALID_CURSOR" })))),
        },
    };
    let end = (start + 2).min(all.len());
    let next = (end < all.len()).then(|| format!("?accountId={account}&after=c{end}%3D%3D"));
    Ok(axum::Json(json!({ "results": all[start..end], "next": next })))
}

async fn fake_bills(headers: HeaderMap, Query(query): Query<HashMap<String, String>>) -> Reply {
    authorized(&headers)?;
    let account = query.get("accountId").cloned().unwrap_or_default();
    if !account.ends_with("-cartao") {
        return Ok(axum::Json(json!({ "page": 1, "total": 0, "totalPages": 0, "results": [] })));
    }
    Ok(axum::Json(json!({
        "page": 1, "total": 2, "totalPages": 1,
        "results": [
            {
                "id": "bill-1",
                "dueDate": "2026-11-12T00:00:00.000Z",
                "billClosingDate": "2026-11-05T00:00:00.000Z",
                "totalAmount": 1200.5,
                "payments": [{ "amount": 1200.5 }]
            },
            {
                "id": "bill-2",
                "dueDate": "2026-12-12T00:00:00.000Z",
                "billClosingDate": "2026-12-04T00:00:00.000Z",
                "totalAmount": 850.0,
                "payments": []
            }
        ]
    })))
}

async fn start_fake() -> (Shared, String) {
    let fake: Shared = Arc::new(Fake::default());
    let router = Router::new()
        .route("/auth", post(fake_auth))
        .route("/connect_token", post(fake_connect_token))
        .route("/items/{id}", get(fake_item).delete(fake_delete_item))
        .route("/accounts", get(fake_accounts))
        .route("/bills", get(fake_bills))
        .route("/investments", get(fake_investments))
        .route("/v2/transactions", get(fake_transactions))
        .with_state(fake.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    (fake, url)
}

fn tx(id: &str, date: &str, description: &str, amount: f64, kind: &str, category: Option<&str>) -> Value {
    json!({
        "id": id, "date": date, "description": description, "amount": amount, "type": kind,
        "status": "POSTED", "category": category, "categoryId": null, "currencyCode": "BRL"
    })
}

fn sandbox_transactions(fake: &Fake, item: &str) {
    let mut map = fake.transactions.lock().unwrap();
    map.insert(
        format!("{item}-conta"),
        vec![
            tx("t-salario", "2026-11-05T12:00:00.000Z", "SALARIO EMPRESA", 8500.0, "CREDIT", Some("Salary")),
            tx("t-mercado", "2026-11-06T12:00:00.000Z", "SUPERMERCADO", -235.5, "DEBIT", Some("Groceries")),
            tx("t-fatura", "2026-11-10T12:00:00.000Z", "PAGTO FATURA", -900.0, "DEBIT", Some("Credit card payment")),
            json!({
                "id": "t-pendente", "date": "2026-11-11T12:00:00.000Z", "description": "UBER", "amount": -20.0,
                "type": "DEBIT", "status": "PENDING", "category": "Taxi and ride-hailing"
            }),
            tx("t-uber", "2026-11-12T12:00:00.000Z", "UBER TRIP", -18.9, "DEBIT", Some("Taxi and ride-hailing")),
        ],
    );
    map.insert(
        format!("{item}-cartao"),
        // Como no sandbox real: compra no cartão chega como CREDIT com valor negativo.
        vec![tx("t-netflix", "2026-11-07T12:00:00.000Z", "NETFLIX.COM", -55.9, "CREDIT", Some("Video streaming"))],
    );
}

// ---------------------------------------------------------------------------------------------
// Backend
// ---------------------------------------------------------------------------------------------

fn state(db: PgPool, pluggy_url: Option<&str>, webhook_secret: Option<&str>) -> AppState {
    let http = reqwest::Client::new();
    let pluggy = pluggy_url.map(|url| {
        Arc::new(Pluggy::new(
            PluggyConfig {
                client_id: "id-teste".into(),
                client_secret: "segredo-teste".into(),
                base_url: url.into(),
                webhook_url: Some("https://api.exemplo/v1/bank/webhook".into()),
                webhook_secret: webhook_secret.map(String::from),
            },
            http.clone(),
        ))
    });
    AppState {
        db,
        http,
        apple: Arc::new(Provider::apple(vec![])),
        google: Arc::new(Provider::google(vec![])),
        allow_dev_login: true,
        limits: Arc::new(Limits::default()),
        client_ip_header: None,
        pluggy,
    }
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, Value) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() { Value::Null } else { serde_json::from_slice(&bytes).unwrap() };
    (status, value)
}

async fn call(app: &Router, method: &str, path: &str, token: Option<&str>, body: Option<Value>) -> (StatusCode, Value) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        request = request.header("authorization", format!("Bearer {token}"));
    }
    let body = match body {
        Some(value) => {
            request = request.header("content-type", "application/json");
            Body::from(value.to_string())
        }
        None => Body::empty(),
    };
    send(app, request.body(body).unwrap()).await
}

/// Entra e devolve (token, id do usuário).
async fn login(app: &Router, name: &str) -> (String, String) {
    let (status, body) = call(app, "POST", "/v1/auth/dev", None, Some(json!({ "name": name }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    (body["token"].as_str().unwrap().to_string(), body["userId"].as_str().unwrap().to_string())
}

async fn entries(app: &Router, token: &str) -> Vec<Value> {
    let (status, body) =
        call(app, "POST", "/v1/sync", Some(token), Some(json!({ "cursor": null, "changes": [] }))).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let mut list: Vec<Value> = body["changes"].as_array().unwrap().clone();
    list.sort_by_key(|record| record["data"]["date"].as_i64());
    list
}

fn titles(list: &[Value]) -> Vec<&str> {
    list.iter().filter(|r| r["deletedAt"].is_null()).map(|r| r["data"]["title"].as_str().unwrap()).collect()
}

async fn connect(app: &Router, fake: &Fake, token: &str, user_id: &str, item: &str) -> (StatusCode, Value) {
    fake.items.lock().unwrap().insert(item.into(), user_id.into());
    call(app, "POST", "/v1/bank/items", Some(token), Some(json!({ "itemId": item }))).await
}

// ---------------------------------------------------------------------------------------------
// Testes
// ---------------------------------------------------------------------------------------------

#[sqlx::test(migrations = "./migrations")]
async fn sem_configuracao_as_rotas_respondem_404(db: PgPool) {
    let app = app(state(db, None, None), &[], None);
    let (token, _) = login(&app, "ana").await;
    let (status, body) = call(&app, "POST", "/v1/bank/connect-token", Some(&token), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["error"], "conexão com bancos não está configurada");
}

#[sqlx::test(migrations = "./migrations")]
async fn connect_token_exige_login_e_leva_o_usuario(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db, Some(&url), None), &[], None);
    let (status, _) = call(&app, "POST", "/v1/bank/connect-token", None, None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (token, user_id) = login(&app, "ana").await;
    let (status, body) = call(&app, "POST", "/v1/bank/connect-token", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body, json!({ "accessToken": "token-do-widget" }));
    let (status, _) = call(&app, "POST", "/v1/bank/connect-token", Some(&token), Some(json!({}))).await;
    assert_eq!(status, StatusCode::OK);

    let bodies = fake.connect_bodies.lock().unwrap().clone();
    assert_eq!(
        bodies[0],
        json!({ "options": {
            "clientUserId": user_id, "webhookUrl": "https://api.exemplo/v1/bank/webhook"
        }})
    );
    // A API key é guardada: dois tokens, um só login na Pluggy.
    assert_eq!(fake.auth_calls.load(Ordering::SeqCst), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn conectar_importa_as_transacoes_como_lancamentos(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;

    let (status, body) = connect(&app, &fake, &token, &user_id, "item-1").await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["imported"], json!({ "created": 4, "updated": 0, "removed": 0 }));
    assert_eq!(body["item"]["itemId"], "item-1");
    assert_eq!(body["item"]["connectorName"], "Pluggy Bank");
    assert_eq!(body["item"]["institution"], "Banco Teste");
    assert!(body["item"]["lastSyncedAt"].as_i64().unwrap() > 0);

    // Fatura paga e transação pendente ficam de fora. A paginação trouxe as 5 da conta corrente.
    let list = entries(&app, &token).await;
    assert_eq!(titles(&list), ["SALARIO EMPRESA", "SUPERMERCADO", "NETFLIX.COM", "UBER TRIP"]);
    assert!(list.iter().all(|r| r["kind"] == "cashEntry"));
    let data: Vec<(&str, i64, &str)> = list
        .iter()
        .map(|r| {
            let d = &r["data"];
            (d["kind"].as_str().unwrap(), d["amountCents"].as_i64().unwrap(), d["category"].as_str().unwrap())
        })
        .collect();
    assert_eq!(
        data,
        [
            ("income", 850_000, "salary"),
            ("expense", 23_550, "food"),
            ("expense", 5_590, "leisure"),
            ("expense", 1_890, "transport")
        ]
    );
    assert_eq!(list[0]["data"]["date"], 1_793_880_000_000_i64);

    let requests = fake.transaction_requests.lock().unwrap().clone();
    assert!(requests.iter().any(|q| q.get("after").map(String::as_str) == Some("c2==")));
    assert!(requests.iter().all(|q| q.get("dateFrom").is_some_and(|d| d.len() == 10)));

    let (status, body) = call(&app, "GET", "/v1/bank/items", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["items"].as_array().unwrap().len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn item_de_outra_pessoa_nao_entra(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db, Some(&url), None), &[], None);
    let (ana, ana_id) = login(&app, "ana").await;
    let (bia, _) = login(&app, "bia").await;

    // Item criado com o id da Ana não pode ser registrado pela Bia.
    fake.items.lock().unwrap().insert("item-ana".into(), ana_id.clone());
    let (status, _) = call(&app, "POST", "/v1/bank/items", Some(&bia), Some(json!({ "itemId": "item-ana" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, "POST", "/v1/bank/items", Some(&bia), Some(json!({ "itemId": "nao-existe" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // Depois que a Ana registra, a Bia não consegue atualizar, apagar nem reconectar.
    let (status, _) = connect(&app, &fake, &ana, &ana_id, "item-ana").await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = call(&app, "POST", "/v1/bank/items/item-ana/refresh", Some(&bia), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = call(&app, "DELETE", "/v1/bank/items/item-ana", Some(&bia), None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) =
        call(&app, "POST", "/v1/bank/connect-token", Some(&bia), Some(json!({ "itemId": "item-ana" }))).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(fake.deleted.lock().unwrap().is_empty());
}

#[sqlx::test(migrations = "./migrations")]
async fn importar_de_novo_nao_duplica_e_respeita_o_que_o_usuario_mudou(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;

    let (status, body) = call(&app, "POST", "/v1/bank/items/item-1/refresh", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["imported"], json!({ "created": 0, "updated": 0, "removed": 0 }));
    assert_eq!(entries(&app, &token).await.len(), 4);

    // O usuário muda a categoria do mercado e apaga o Uber.
    let list = entries(&app, &token).await;
    let mut mercado = list.iter().find(|r| r["data"]["title"] == "SUPERMERCADO").unwrap().clone();
    mercado["data"]["category"] = json!("leisure");
    mercado["updatedAt"] = json!(mercado["updatedAt"].as_i64().unwrap() + 10);
    let mut uber = list.iter().find(|r| r["data"]["title"] == "UBER TRIP").unwrap().clone();
    uber["deletedAt"] = json!(uber["updatedAt"].as_i64().unwrap() + 10);
    uber["updatedAt"] = uber["deletedAt"].clone();
    let (status, _) =
        call(&app, "POST", "/v1/sync", Some(&token), Some(json!({ "cursor": null, "changes": [mercado, uber] }))).await;
    assert_eq!(status, StatusCode::OK);

    // Na Pluggy, mudam as descrições do mercado, do Uber e do salário.
    {
        let mut map = fake.transactions.lock().unwrap();
        for record in map.get_mut("item-1-conta").unwrap() {
            let old = record["description"].as_str().unwrap().to_string();
            record["description"] = json!(format!("{old} (2)"));
        }
    }
    let (_, body) = call(&app, "POST", "/v1/bank/items/item-1/refresh", Some(&token), None).await;
    // Só o salário estava intacto: é o único atualizado. O pagamento da fatura continua de fora.
    assert_eq!(body["imported"], json!({ "created": 0, "updated": 1, "removed": 0 }));
    let list = entries(&app, &token).await;
    assert_eq!(titles(&list), ["SALARIO EMPRESA (2)", "SUPERMERCADO", "NETFLIX.COM"]);
    let mercado = list.iter().find(|r| r["data"]["title"] == "SUPERMERCADO").unwrap();
    assert_eq!(mercado["data"]["category"], "leisure");
}

#[sqlx::test(migrations = "./migrations")]
async fn outro_aparelho_recebe_as_transacoes_pelo_cursor(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    let (_, before) =
        call(&app, "POST", "/v1/sync", Some(&token), Some(json!({ "cursor": null, "changes": [] }))).await;
    let cursor = before["cursor"].clone();

    connect(&app, &fake, &token, &user_id, "item-1").await;
    let (_, after) =
        call(&app, "POST", "/v1/sync", Some(&token), Some(json!({ "cursor": cursor, "changes": [] }))).await;
    assert_eq!(after["changes"].as_array().unwrap().len(), 4);
    assert_eq!(after["cursor"].as_i64().unwrap(), cursor.as_i64().unwrap() + 4);
}

fn signed_webhook(body: &Value, secret: &str) -> Request<Body> {
    let raw = body.to_string();
    let t = time::OffsetDateTime::now_utc().unix_timestamp();
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    mac.update(format!("{t}.{raw}").as_bytes());
    let signature = format!("t={t},v1={}", hex::encode(mac.finalize().into_bytes()));
    Request::post("/v1/bank/webhook")
        .header("content-type", "application/json")
        .header("x-pluggy-signature", signature)
        .body(Body::from(raw))
        .unwrap()
}

#[sqlx::test(migrations = "./migrations")]
async fn webhook_assinado_importa_o_que_chegou(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db, Some(&url), Some(SECRET)), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    let (status, _) = connect(&app, &fake, &token, &user_id, "item-1").await;
    assert_eq!(status, StatusCode::OK);
    assert!(entries(&app, &token).await.is_empty());

    sandbox_transactions(&fake, "item-1");
    let event =
        json!({ "event": "transactions/created", "eventId": "e1", "itemId": "item-1", "accountId": "item-1-conta" });

    // Sem assinatura, ou assinada com outro segredo: recusa.
    let (status, _) = call(&app, "POST", "/v1/bank/webhook", None, Some(event.clone())).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _) = send(&app, signed_webhook(&event, "whsec_outro")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(entries(&app, &token).await.is_empty());

    let (status, _) = send(&app, signed_webhook(&event, SECRET)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(entries(&app, &token).await.len(), 4);

    // Item desconhecido só confirma o recebimento.
    let unknown = json!({ "event": "item/updated", "itemId": "outro" });
    let (status, _) = send(&app, signed_webhook(&unknown, SECRET)).await;
    assert_eq!(status, StatusCode::OK);

    // item/deleted tira o banco da lista e mantém o que foi importado.
    let deleted = json!({ "event": "item/deleted", "itemId": "item-1" });
    let (status, _) = send(&app, signed_webhook(&deleted, SECRET)).await;
    assert_eq!(status, StatusCode::OK);
    let (_, body) = call(&app, "GET", "/v1/bank/items", Some(&token), None).await;
    assert_eq!(body["items"], json!([]));
    assert_eq!(entries(&app, &token).await.len(), 4);
}

#[sqlx::test(migrations = "./migrations")]
async fn desconectar_apaga_na_pluggy_e_mantem_os_lancamentos(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;

    let (status, _) = call(&app, "DELETE", "/v1/bank/items/item-1", Some(&token), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert_eq!(*fake.deleted.lock().unwrap(), ["item-1"]);
    let (_, body) = call(&app, "GET", "/v1/bank/items", Some(&token), None).await;
    assert_eq!(body["items"], json!([]));
    assert_eq!(entries(&app, &token).await.len(), 4);
}

#[sqlx::test(migrations = "./migrations")]
async fn excluir_a_conta_apaga_os_itens_na_pluggy(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db.clone(), Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;
    connect(&app, &fake, &token, &user_id, "item-2").await;

    let (status, _) = call(&app, "DELETE", "/v1/account", Some(&token), None).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let mut deleted = fake.deleted.lock().unwrap().clone();
    deleted.sort();
    assert_eq!(deleted, ["item-1", "item-2"]);
    let left: i64 = sqlx::query_scalar("SELECT count(*) FROM bank_items").fetch_one(&db).await.unwrap();
    assert_eq!(left, 0);
}

#[sqlx::test(migrations = "./migrations")]
async fn falha_na_pluggy_vira_502(db: PgPool) {
    // Endereço onde ninguém escuta.
    let app = app(state(db, Some("http://127.0.0.1:9"), None), &[], None);
    let (token, _) = login(&app, "ana").await;
    let (status, body) = call(&app, "POST", "/v1/bank/connect-token", Some(&token), None).await;
    assert_eq!(status, StatusCode::BAD_GATEWAY);
    assert_eq!(body["error"], "o serviço do banco não respondeu: tente de novo em instantes");
}

#[sqlx::test(migrations = "./migrations")]
async fn regra_nova_que_deixa_de_fora_apaga_o_que_ja_tinha_entrado(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;
    assert_eq!(titles(&entries(&app, &token).await).len(), 4);

    // Na Pluggy, o mercado passa a ser transferência entre contas do mesmo titular, e o salário também.
    {
        let mut map = fake.transactions.lock().unwrap();
        for record in map.get_mut("item-1-conta").unwrap() {
            if record["id"] == "t-mercado" || record["id"] == "t-salario" {
                record["category"] = json!("Same person transfer - PIX");
            }
        }
    }
    // O usuário tinha editado o salário: esse fica.
    let list = entries(&app, &token).await;
    let mut salario = list.iter().find(|r| r["data"]["title"] == "SALARIO EMPRESA").unwrap().clone();
    salario["data"]["title"] = json!("Salário de novembro");
    salario["updatedAt"] = json!(salario["updatedAt"].as_i64().unwrap() + 10);
    call(&app, "POST", "/v1/sync", Some(&token), Some(json!({ "cursor": null, "changes": [salario] }))).await;

    let (_, body) = call(&app, "POST", "/v1/bank/items/item-1/refresh", Some(&token), None).await;
    assert_eq!(body["imported"], json!({ "created": 0, "updated": 0, "removed": 1 }));
    assert_eq!(titles(&entries(&app, &token).await), ["Salário de novembro", "NETFLIX.COM", "UBER TRIP"]);
}

fn by_kind<'a>(list: &'a [Value], kind: &str) -> Vec<&'a Value> {
    list.iter().filter(|r| r["kind"] == kind && r["deletedAt"].is_null()).collect()
}

#[sqlx::test(migrations = "./migrations")]
async fn cofrinho_de_emergencia_e_investimentos_entram_pelo_saldo(db: PgPool) {
    let (fake, url) = start_fake().await;
    sandbox_transactions(&fake, "item-1");
    *fake.reserve.lock().unwrap() = Some(6650.58);
    *fake.investments.lock().unwrap() = vec![
        json!({ "id": "cdb-1", "name": "CDB - BANCO TESTE", "type": "FIXED_INCOME", "subtype": "CDB",
                "balance": 1520.84, "dueDate": "2031-09-09T00:00:00.000Z", "status": "ACTIVE" }),
        json!({ "id": "cdb-2", "name": "CDB - BANCO TESTE", "type": "FIXED_INCOME", "subtype": "CDB",
                "balance": 7104.72, "status": "ACTIVE" }),
        // Cofrinho com liquidez diária: entra como reserva.
        json!({ "id": "cofre", "name": "CDB - BANCO TESTE", "type": "FIXED_INCOME", "subtype": "CDB",
                "balance": 300.0, "purchaseDate": "2026-10-08T03:00:00.000Z",
                "gracePeriodDate": "2026-10-08T03:00:00.000Z", "status": "ACTIVE" }),
    ];
    // Guardar no cofrinho não é gasto.
    fake.transactions.lock().unwrap().get_mut("item-1-conta").unwrap().push(tx(
        "t-guardou",
        "2026-11-20T12:00:00.000Z",
        "Dinheiro reservado Emergências",
        -500.0,
        "DEBIT",
        None,
    ));
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    let (_, body) = connect(&app, &fake, &token, &user_id, "item-1").await;
    // 4 lançamentos + 1 reserva (só o cofrinho de emergência) + 1 cofrinho com liquidez diária + 2 investimentos.
    assert_eq!(body["imported"], json!({ "created": 8, "updated": 0, "removed": 0 }));

    let list = entries(&app, &token).await;
    assert_eq!(by_kind(&list, "cashEntry").len(), 4);
    let reserve = by_kind(&list, "reserveMovement");
    assert_eq!(reserve.len(), 2);
    let emergencia = reserve.iter().find(|r| r["data"]["note"] == "Emergências (Banco Teste)").unwrap();
    assert_eq!(emergencia["data"]["amountCents"], 665_058);
    let date = emergencia["data"]["date"].clone();
    assert!(reserve.iter().any(|r| r["data"]["amountCents"] == 30_000));
    let investments = by_kind(&list, "investment");
    assert_eq!(investments.len(), 2);
    assert_eq!(investments[0]["data"]["modality"], "cdb");

    // O saldo do cofrinho muda e um CDB é resgatado.
    *fake.reserve.lock().unwrap() = Some(7000.0);
    fake.investments.lock().unwrap().remove(1);
    let (_, body) = call(&app, "POST", "/v1/bank/items/item-1/refresh", Some(&token), None).await;
    assert_eq!(body["imported"], json!({ "created": 0, "updated": 1, "removed": 1 }));
    let list = entries(&app, &token).await;
    let reserve = by_kind(&list, "reserveMovement");
    let emergencia = reserve.iter().find(|r| r["data"]["note"] == "Emergências (Banco Teste)").unwrap();
    assert_eq!(emergencia["data"]["amountCents"], 700_000);
    assert_eq!(emergencia["data"]["date"], date, "a data da reserva não muda");
    assert_eq!(by_kind(&list, "investment").len(), 1);
}

#[sqlx::test(migrations = "./migrations")]
async fn lista_saldos_por_cartoes_e_contas(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db.clone(), Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;
    sqlx::query(
        "INSERT INTO bank_items (item_id, user_id, connector_name, institution, status)
         VALUES ($1, $2::uuid, 'MeuPluggy', 'Banco Antigo', 'UPDATED')",
    )
    .bind("item-vazio")
    .bind(&user_id)
    .execute(&db)
    .await
    .unwrap();

    let (status, body) = call(&app, "GET", "/v1/bank/accounts", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let accounts = body["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["kind"], "BANK");
    assert_eq!(accounts[0]["balanceCents"], 10_000);
    assert_eq!(accounts[1]["kind"], "CREDIT");
    assert_eq!(accounts[1]["balanceCents"], 5_000);
    let unavailable = body["unavailable"].as_array().unwrap();
    assert_eq!(unavailable.len(), 1);
    assert_eq!(unavailable[0]["itemId"], "item-vazio");
    assert_eq!(unavailable[0]["institution"], "Banco Antigo");
}

#[sqlx::test(migrations = "./migrations")]
async fn lista_faturas_mensais_dos_cartoes(db: PgPool) {
    let (fake, url) = start_fake().await;
    let app = app(state(db, Some(&url), None), &[], None);
    let (token, user_id) = login(&app, "ana").await;
    connect(&app, &fake, &token, &user_id, "item-1").await;

    let (status, body) = call(&app, "GET", "/v1/bank/bills", Some(&token), None).await;
    assert_eq!(status, StatusCode::OK);
    let cards = body["cards"].as_array().unwrap();
    assert_eq!(cards.len(), 1);
    let bills = cards[0]["bills"].as_array().unwrap();
    assert_eq!(bills.len(), 2);
    assert_eq!(bills[0]["month"], "2026-11");
    assert_eq!(bills[0]["amountCents"], 120_050);
    assert_eq!(bills[0]["status"], "paid");
    assert_eq!(bills[1]["month"], "2026-12");
    assert_eq!(bills[1]["amountCents"], 85_000);
    assert_eq!(bills[1]["status"], "closed");
}
