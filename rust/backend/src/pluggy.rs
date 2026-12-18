//! Cliente da API da Pluggy (agregador de Open Finance). Documentação em https://docs.pluggy.ai.
//!
//! O `clientSecret` fica só aqui no servidor. O app e o site recebem apenas o connect token,
//! que vale 30 minutos e serve para abrir o widget de conexão (Pluggy Connect).

use std::time::{Duration, Instant};

use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Mutex;

/// A API key da Pluggy vale 2 horas. Renovamos um pouco antes.
const API_KEY_TTL: Duration = Duration::from_secs(110 * 60);

/// Configuração lida das variáveis `PLUGGY_*`.
#[derive(Clone, Debug)]
pub struct PluggyConfig {
    pub client_id: String,
    pub client_secret: String,
    /// `https://api.pluggy.ai` em produção. Os testes apontam para um servidor falso.
    pub base_url: String,
    /// Endereço público de `/v1/bank/webhook`, enviado no connect token. Vazio: sem webhook.
    pub webhook_url: Option<String>,
    /// Segredo de assinatura dos webhooks (`whsec_...`). Com ele, só aceitamos chamadas assinadas.
    pub webhook_secret: Option<String>,
}

impl PluggyConfig {
    /// Lê as variáveis. Sem `PLUGGY_CLIENT_ID` e `PLUGGY_CLIENT_SECRET`, o Open Finance fica desligado.
    pub fn from_env() -> Option<Self> {
        let var = |name: &str| std::env::var(name).ok().map(|value| value.trim().to_string()).filter(|v| !v.is_empty());
        Some(Self {
            client_id: var("PLUGGY_CLIENT_ID")?,
            client_secret: var("PLUGGY_CLIENT_SECRET")?,
            base_url: var("PLUGGY_API_URL").unwrap_or_else(|| "https://api.pluggy.ai".into()),
            webhook_url: var("PLUGGY_WEBHOOK_URL"),
            webhook_secret: var("PLUGGY_WEBHOOK_SECRET"),
        })
    }
}

#[derive(Debug, thiserror::Error)]
pub enum PluggyError {
    #[error("Pluggy respondeu {status} em {path}: {body}")]
    Status { status: u16, path: String, body: String },
    #[error("falha ao falar com a Pluggy: {0}")]
    Http(#[from] reqwest::Error),
}

impl PluggyError {
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Status { status: 404, .. })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Item {
    pub id: String,
    #[serde(default)]
    pub client_user_id: Option<String>,
    #[serde(default)]
    pub status: Option<String>,
    #[serde(default)]
    pub connector: Option<Connector>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Connector {
    #[serde(default)]
    pub name: Option<String>,
}

impl Item {
    pub fn connector_name(&self) -> String {
        self.connector.as_ref().and_then(|connector| connector.name.clone()).unwrap_or_else(|| "Banco".into())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub id: String,
    /// `BANK` ou `CREDIT`.
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub number: Option<String>,
    #[serde(default)]
    pub balance: Option<f64>,
    #[serde(default)]
    pub credit_data: Option<CreditData>,
    /// Só em conta corrente. Traz os cofrinhos/reservas (`reservedBalances`), como o "Emergências" do Mercado Pago.
    #[serde(default)]
    pub bank_data: Option<BankData>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditData {
    #[serde(default)]
    pub credit_limit: Option<f64>,
    #[serde(default)]
    pub available_credit_limit: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BankData {
    #[serde(default)]
    pub reserved_balances: Option<Vec<ReservedBalance>>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReservedBalance {
    #[serde(default)]
    pub name: Option<String>,
    pub identification: String,
    #[serde(default)]
    pub available_amounts: Vec<ReservedAmount>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ReservedAmount {
    pub amount: f64,
}

/// Investimento (`GET /investments`), como os CDBs do Itaú.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Investment {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    /// `FIXED_INCOME`, `MUTUAL_FUND`, `SECURITY`, `EQUITY`, `ETF`, `COE`...
    #[serde(rename = "type", default)]
    pub kind: Option<String>,
    /// `CDB`, `LCI`, `LCA`, `TREASURY`, `STOCK`, `REAL_ESTATE_FUND`...
    #[serde(default)]
    pub subtype: Option<String>,
    #[serde(default)]
    pub balance: Option<f64>,
    /// Data do saldo (é o dia de hoje, não a da aplicação).
    #[serde(default)]
    pub date: Option<String>,
    /// Data da aplicação.
    #[serde(default)]
    pub purchase_date: Option<String>,
    #[serde(default)]
    pub issue_date: Option<String>,
    /// Fim da carência. No dia da aplicação (ou antes) quer dizer liquidez diária.
    #[serde(default)]
    pub grace_period_date: Option<String>,
    /// Valor aplicado.
    #[serde(default)]
    pub amount_original: Option<f64>,
    #[serde(default)]
    pub due_date: Option<String>,
    /// `ACTIVE`, `PENDING` ou `TOTAL_WITHDRAWAL`.
    #[serde(default)]
    pub status: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Bill {
    pub id: String,
    #[serde(default)]
    pub due_date: Option<String>,
    #[serde(default)]
    pub bill_closing_date: Option<String>,
    #[serde(default)]
    pub total_amount: Option<f64>,
    #[serde(default)]
    pub payments: Vec<BillPayment>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BillPayment {
    #[serde(default)]
    pub amount: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreditCardMetadata {
    #[serde(default)]
    pub bill_id: Option<String>,
}

/// Transação como a Pluggy devolve. Só os campos que usamos.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Transaction {
    pub id: String,
    /// ISO 8601 em UTC.
    pub date: String,
    #[serde(default)]
    pub description: Option<String>,
    pub amount: f64,
    /// `DEBIT` (saída) ou `CREDIT` (entrada).
    #[serde(rename = "type")]
    pub kind: String,
    /// `PENDING` ou `POSTED`.
    #[serde(default)]
    pub status: Option<String>,
    /// Nome da categoria em inglês, como "Transfer - TED". Pode vir vazio sem a categorização.
    #[serde(default)]
    pub category: Option<String>,
    /// Código de 8 dígitos, como "01010000".
    #[serde(default)]
    pub category_id: Option<String>,
    #[serde(default)]
    pub credit_card_metadata: Option<CreditCardMetadata>,
}

#[derive(Deserialize)]
struct Page<T> {
    results: Vec<T>,
    #[serde(default)]
    next: Option<String>,
}

pub struct Pluggy {
    pub config: PluggyConfig,
    http: reqwest::Client,
    api_key: Mutex<Option<(String, Instant)>>,
}

impl Pluggy {
    pub fn new(config: PluggyConfig, http: reqwest::Client) -> Self {
        Self { config, http, api_key: Mutex::new(None) }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.config.base_url.trim_end_matches('/'))
    }

    async fn check(path: &str, response: reqwest::Response) -> Result<reqwest::Response, PluggyError> {
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }
        let body: String = response.text().await.unwrap_or_default().chars().take(500).collect();
        Err(PluggyError::Status { status: status.as_u16(), path: path.into(), body })
    }

    /// API key de `POST /auth`, guardada em memória enquanto vale.
    async fn api_key(&self) -> Result<String, PluggyError> {
        let mut cached = self.api_key.lock().await;
        if let Some((key, at)) = cached.as_ref()
            && at.elapsed() < API_KEY_TTL
        {
            return Ok(key.clone());
        }
        let body = json!({ "clientId": self.config.client_id, "clientSecret": self.config.client_secret });
        let response = self.http.post(self.url("/auth")).json(&body).send().await?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Auth {
            api_key: String,
        }
        let auth: Auth = Self::check("/auth", response).await?.json().await?;
        *cached = Some((auth.api_key.clone(), Instant::now()));
        Ok(auth.api_key)
    }

    async fn send(&self, request: reqwest::RequestBuilder, path: &str) -> Result<reqwest::Response, PluggyError> {
        let key = self.api_key().await?;
        let response = request.header("X-API-KEY", key).send().await?;
        if response.status() == reqwest::StatusCode::UNAUTHORIZED {
            // A chave pode ter sido revogada antes da hora: esquece e deixa a próxima chamada pedir outra.
            *self.api_key.lock().await = None;
        }
        Self::check(path, response).await
    }

    /// Cria o token do widget. Com `item_id`, o widget reconecta aquele item em vez de criar outro.
    pub async fn connect_token(&self, client_user_id: &str, item_id: Option<&str>) -> Result<String, PluggyError> {
        // Sem `avoidDuplicates`: no MeuPluggy cada conexão escolhe um banco só, e a trava recusava o segundo
        // banco do mesmo login com ITEM_USER_ALREADY_EXISTS. Duplicados de transação já são evitados na importação.
        let mut options = json!({ "clientUserId": client_user_id });
        if let Some(url) = &self.config.webhook_url {
            options["webhookUrl"] = Value::String(url.clone());
        }
        let mut body = json!({ "options": options });
        if let Some(item_id) = item_id {
            body["itemId"] = Value::String(item_id.into());
        }
        let response = self.send(self.http.post(self.url("/connect_token")).json(&body), "/connect_token").await?;
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Token {
            access_token: String,
        }
        Ok(response.json::<Token>().await?.access_token)
    }

    pub async fn item(&self, item_id: &str) -> Result<Item, PluggyError> {
        let path = format!("/items/{item_id}");
        Ok(self.send(self.http.get(self.url(&path)), &path).await?.json().await?)
    }

    /// Apaga o item na Pluggy, o que também revoga o consentimento. Item que já não existe conta como apagado.
    pub async fn delete_item(&self, item_id: &str) -> Result<(), PluggyError> {
        let path = format!("/items/{item_id}");
        match self.send(self.http.delete(self.url(&path)), &path).await {
            Ok(_) => Ok(()),
            Err(error) if error.is_not_found() => Ok(()),
            Err(error) => Err(error),
        }
    }

    pub async fn accounts(&self, item_id: &str) -> Result<Vec<Account>, PluggyError> {
        let request = self.http.get(self.url("/accounts")).query(&[("itemId", item_id), ("pageSize", "500")]);
        Ok(self.send(request, "/accounts").await?.json::<Page<Account>>().await?.results)
    }

    pub async fn bills(&self, account_id: &str) -> Result<Vec<Bill>, PluggyError> {
        let request = self.http.get(self.url("/bills")).query(&[("accountId", account_id), ("pageSize", "500")]);
        Ok(self.send(request, "/bills").await?.json::<Page<Bill>>().await?.results)
    }

    pub async fn investments(&self, item_id: &str) -> Result<Vec<Investment>, PluggyError> {
        let request = self.http.get(self.url("/investments")).query(&[("itemId", item_id), ("pageSize", "500")]);
        Ok(self.send(request, "/investments").await?.json::<Page<Investment>>().await?.results)
    }

    /// Todas as transações da conta desde `date_from` (`AAAA-MM-DD`), seguindo o cursor de `/v2/transactions`.
    pub async fn transactions(&self, account_id: &str, date_from: &str) -> Result<Vec<Transaction>, PluggyError> {
        let mut all = Vec::new();
        let mut after: Option<String> = None;
        // Limite de segurança: 200 páginas de 500 já são 100 mil transações.
        for _ in 0..200 {
            let mut query = vec![("accountId", account_id.to_string()), ("dateFrom", date_from.to_string())];
            if let Some(cursor) = &after {
                query.push(("after", cursor.clone()));
            }
            let request = self.http.get(self.url("/v2/transactions")).query(&query);
            let page: Page<Transaction> = self.send(request, "/v2/transactions").await?.json().await?;
            all.extend(page.results);
            after = page.next.as_deref().and_then(cursor_from_next);
            if after.is_none() {
                break;
            }
        }
        Ok(all)
    }
}

/// O `next` vem como `?accountId=...&after=XYZ`, com o cursor já codificado para URL (`...%3D%3D`).
/// Pegamos só o `after` e decodificamos, porque o `query()` do reqwest codifica de novo.
fn cursor_from_next(next: &str) -> Option<String> {
    let query = next.split_once('?').map_or(next, |(_, query)| query);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .find(|(key, _)| *key == "after")
        .map(|(_, value)| percent_decode(value))
        .filter(|value| !value.is_empty())
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let decoded = (bytes[i] == b'%')
            .then(|| bytes.get(i + 1..i + 3))
            .flatten()
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match decoded {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(if bytes[i] == b'+' { b' ' } else { bytes[i] });
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn le_o_cursor_do_next() {
        assert_eq!(cursor_from_next("?accountId=a&after=abc"), Some("abc".into()));
        assert_eq!(cursor_from_next("after=xyz"), Some("xyz".into()));
        assert_eq!(cursor_from_next("?accountId=a"), None);
        assert_eq!(cursor_from_next("?after="), None);
        // Como vem da Pluggy de verdade: base64 com o "=" codificado.
        assert_eq!(cursor_from_next("?accountId=a&after=YWJj%3D%3D"), Some("YWJj==".into()));
        assert_eq!(cursor_from_next("?after=a%2Fb%2B"), Some("a/b+".into()));
        assert_eq!(cursor_from_next("?after=100%"), Some("100%".into()));
    }
}
