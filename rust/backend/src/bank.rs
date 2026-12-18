//! Open Finance pela Pluggy: conexão de bancos e importação de transações como `cashEntry`.
//!
//! - `POST /v1/bank/connect-token`: token para abrir o widget da Pluggy no app ou no site.
//! - `POST /v1/bank/items`: o cliente avisa que conectou um banco; o servidor confere e importa.
//! - `GET /v1/bank/items`: bancos conectados.
//! - `POST /v1/bank/items/{id}/refresh`: importa de novo.
//! - `DELETE /v1/bank/items/{id}`: desconecta (revoga o consentimento) e mantém o que já foi importado.
//! - `POST /v1/bank/webhook`: avisos da Pluggy. O aviso é só um sinal: os dados vêm sempre da API.
//!
//! As transações viram registros comuns da tabela `records`, então chegam ao app e ao site pelo `/v1/sync`.
//! O id do registro sai de (usuário, id da transação), por isso importar de novo não duplica.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use hmac::{Hmac, KeyInit, Mac};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;
use sqlx::types::Json as DbJson;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use uuid::Uuid;

use crate::AppState;
use crate::auth::AuthUser;
use crate::error::ApiError;
use crate::pluggy::{Account, Bill, Investment, Pluggy, PluggyError, Transaction};

/// Namespace dos UUID v5 dos registros importados. Não mude: mudaria os ids e duplicaria tudo.
const IMPORT_NAMESPACE: Uuid = Uuid::from_u128(0x6b1f_2c0e_9a4d_4e1b_8f3a_5c7d_0e2f_1a90);

/// Quantos dias para trás buscamos. O Open Finance entrega até 12 meses.
const HISTORY_DAYS: i64 = 365;

/// Tempo que o webhook espera a importação antes de responder. A Pluggy exige resposta em 10 segundos.
const WEBHOOK_WAIT: Duration = Duration::from_secs(8);

// ---------------------------------------------------------------------------------------------
// Conversão de transação da Pluggy para `cashEntry`
// ---------------------------------------------------------------------------------------------

/// `data` de um `cashEntry`, mais a origem. Campos a mais são guardados e ignorados pelos clientes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportedEntry {
    pub title: String,
    pub amount_cents: i64,
    pub date: i64,
    /// `income` ou `expense`.
    pub kind: String,
    pub category: String,
    pub source: String,
    pub external_id: String,
}

fn lower(text: Option<&str>) -> String {
    text.unwrap_or_default().trim().to_lowercase()
}

/// Movimentos que não são receita nem gasto de verdade e ficam de fora:
/// transferências entre contas do mesmo titular (04), investimentos (03, menos os rendimentos 0306)
/// e o pagamento da fatura do cartão (05100000), porque os gastos do cartão já entram um por um.
/// Códigos conferidos em `GET /categories` da Pluggy em 26/11/2026. Sem código, vale o nome.
fn is_internal_movement(category_id: &str, category: &str) -> bool {
    if !category_id.is_empty() {
        return category_id.starts_with("04")
            || category_id == "05100000"
            || (category_id.starts_with("03") && !category_id.starts_with("0306"));
    }
    category.starts_with("same person transfer") || category == "credit card payment" || category == "investments"
}

/// Fica de fora pelo texto: pagamento da fatura que chega sem categoria (visto no Nubank, Itaú e Mercado Pago
/// reais) e dinheiro guardado ou tirado do cofrinho do próprio banco ("Dinheiro reservado Emergências"), que não é
/// gasto nem ganho: o saldo do cofrinho entra como reserva (`reserve_snapshots`).
fn is_card_bill_payment(text: &str) -> bool {
    [
        "PAGAMENTO DE FATURA",
        "PAGAMENTO FATURA",
        "PAGTO FATURA",
        "PAG FATURA",
        " DINHEIRO RESERVADO",
        " DINHEIRO RETIRADO",
    ]
    .iter()
    .any(|key| text.contains(key))
}

/// Fica de fora: movimento interno pela categoria ou pagamento de fatura pelo texto.
fn is_skipped(transaction: &Transaction) -> bool {
    is_internal_movement(
        transaction.category_id.as_deref().unwrap_or_default(),
        &lower(transaction.category.as_deref()),
    ) || is_card_bill_payment(&normalize(transaction.description.as_deref().unwrap_or_default()))
}

/// Maiúsculas, sem acento, só letras e números separados por um espaço, com espaço nas pontas
/// (" IFD PIZZARIA PAGANUCCI "). Assim as palavras-chave casam com palavras inteiras.
pub fn normalize(text: &str) -> String {
    let plain: String = text
        .chars()
        .map(|c| match c {
            'á' | 'à' | 'ã' | 'â' | 'ä' | 'Á' | 'À' | 'Ã' | 'Â' | 'Ä' => 'A',
            'é' | 'ê' | 'è' | 'ë' | 'É' | 'Ê' | 'È' | 'Ë' => 'E',
            'í' | 'î' | 'ì' | 'ï' | 'Í' | 'Î' | 'Ì' | 'Ï' => 'I',
            'ó' | 'ô' | 'õ' | 'ò' | 'ö' | 'Ó' | 'Ô' | 'Õ' | 'Ò' | 'Ö' => 'O',
            'ú' | 'û' | 'ù' | 'ü' | 'Ú' | 'Û' | 'Ù' | 'Ü' => 'U',
            'ç' | 'Ç' => 'C',
            c if c.is_ascii_alphanumeric() => c.to_ascii_uppercase(),
            _ => ' ',
        })
        .collect();
    format!(" {} ", plain.split_whitespace().collect::<Vec<_>>().join(" "))
}

/// Palavras-chave por categoria, para quando a Pluggy não categoriza (o plano grátis manda quase tudo sem).
/// Termina em `*`: começo de palavra ("SUPERMERC*" casa com "SUPERMERCADO"). Sem `*`: palavra inteira.
/// A ordem importa: "UBER EATS" é comida antes de "UBER" ser transporte.
const KEYWORDS: &[(&str, &[&str])] = &[
    (
        "food",
        &[
            "UBER EATS",
            "IFD",
            "IFOOD",
            "RAPPI",
            "ZE DELIVERY",
            "SUPERMERC*",
            "HIPERMERC*",
            "MERCADINHO",
            "MERCEARIA",
            "ATACAD*",
            "ATACAREJO",
            "ASSAI",
            "CARREFOUR",
            "PAO DE ACUCAR",
            "SAMS",
            "TONIN",
            "SAVEGNAGO",
            "HORTIFRUTI",
            "SACOLAO",
            "ACOUGUE",
            "EMPORIO",
            "PADARIA",
            "PANIFIC*",
            "PADOCA",
            "RESTAUR*",
            "LANCH*",
            "PIZZ*",
            "PASTEL*",
            "BURGER",
            "HAMBURG*",
            "BBQ",
            "CHURRASC*",
            "MCDONALD*",
            "SUBWAY",
            "HABIB*",
            "BOBS",
            "SORVET*",
            "ACAI",
            "CAFE",
            "CAFETERIA",
            "DOCERIA",
            "CHOPP*",
            "CERVEJ*",
        ],
    ),
    (
        "transport",
        &[
            "UBER",
            "99APP",
            "99POP",
            "99 TAXI",
            "CABIFY",
            "POSTO",
            "AUTO POSTO",
            "GAS STATION",
            "SHELL",
            "IPIRANGA",
            "PETROBRAS",
            "COMBUST*",
            "ESTACIONA*",
            "PEDAGIO",
            "SEM PARAR",
            "CONECTCAR",
            "VELOE",
            "METRO",
            "ONIBUS",
            "BILHETE UNICO",
            "MECANIC*",
            "AUTO PECAS",
            "DETRAN",
            "IPVA",
        ],
    ),
    (
        "health",
        &[
            "FARMACIA*",
            "DROGA*",
            "RAIA",
            "PACHECO",
            "PAGUE MENOS",
            "PANVEL",
            "HOSPITAL*",
            "CLINICA*",
            "LABORAT*",
            "ODONTO*",
            "DENTIST*",
            "ACADEMIA*",
            "SMART FIT",
            "SMARTFIT",
            "BLUEFIT",
            "IRONBERG",
            "UNIMED",
            "SUPLEMENT*",
        ],
    ),
    (
        "housing",
        &[
            "ALUGUEL",
            "CONDOMIN*",
            "IPTU",
            "CPFL",
            "ENEL",
            "CEMIG",
            "COPEL",
            "SABESP",
            "SANEAMENTO",
            "ENERGIA",
            "LEROY",
            "TELHANORTE",
        ],
    ),
    ("education", &["ESCOLA", "COLEGIO", "FACULDADE", "UNIVERSIDADE", "CURSO*", "UDEMY", "ALURA", "COURSERA"]),
    (
        "leisure",
        &[
            "NETFLIX",
            "SPOTIFY",
            "DISNEY*",
            "HBO",
            "PRIME VIDEO",
            "AMAZON PRIME",
            "YOUTUBE",
            "GLOBOPLAY",
            "DEEZER",
            "STEAM*",
            "PLAYSTATION",
            "XBOX",
            "NINTENDO",
            "CINEMA*",
            "CINEMARK",
            "MOVIECOM",
            "CINEPOLIS",
            "INGRESSO*",
            "SYMPLA",
            "TICKET*",
            "EVENTIM",
            "AIRBNB",
            "HOTE*",
            "BOOKING",
            "LATAM",
            "GOL LINHAS",
            "AZUL LINHAS",
            "DECOLAR",
        ],
    ),
    (
        "bills",
        &[
            "VIVO",
            "CLARO",
            "TIM",
            "OI",
            "INTERNET",
            "TELEFON*",
            "TARIFA*",
            "IOF",
            "ANUIDADE",
            "SEGURO*",
            "JUROS",
            "FINANCIAMENTO",
            "HYUNDAI CAPITAL",
        ],
    ),
];

const SALARY_KEYWORDS: &[&str] =
    &["SALARIO", "PROVENTOS", "FOLHA DE PAGAMENTO", "COOP DE TRABALHO", "COOPERATIVA DE TRABALHO"];

fn matches(text: &str, key: &str) -> bool {
    match key.strip_suffix('*') {
        Some(stem) => text.contains(&format!(" {stem}")),
        None => text.contains(&format!(" {key} ")),
    }
}

/// Categoria pelo texto da transação (`text` já passado por `normalize`). `None` quando nada casa.
pub fn keyword_category(kind: &str, text: &str) -> Option<&'static str> {
    if kind == "income" {
        return SALARY_KEYWORDS.iter().any(|key| matches(text, key)).then_some("salary");
    }
    KEYWORDS.iter().find(|(_, keys)| keys.iter().any(|key| matches(text, key))).map(|(category, _)| *category)
}

/// Título sem o separador "|" que alguns bancos usam: "Compra no débito|PANIFICADORA" vira "PANIFICADORA" e
/// "Transferência enviada pelo Pix|FULANO" vira "Transferência enviada pelo Pix · FULANO".
pub fn clean_title(description: Option<&str>) -> String {
    let text = description.unwrap_or_default().split_whitespace().collect::<Vec<_>>().join(" ");
    let title = match text.split_once('|') {
        Some((before, after)) if !after.trim().is_empty() => {
            let (before, after) = (before.trim(), after.trim());
            if before.is_empty() || normalize(before).starts_with(" COMPRA") {
                after.to_string()
            } else {
                format!("{before} · {after}")
            }
        }
        _ => text.replace('|', " ").trim().to_string(),
    };
    let title = if title.is_empty() { "Transação do banco".to_string() } else { title };
    title.chars().take(120).collect()
}

/// Categoria do funnycoins a partir do código de 8 dígitos da Pluggy. Sem código, tenta pelo nome em inglês.
pub fn map_category(kind: &str, category: Option<&str>, category_id: Option<&str>) -> &'static str {
    let id = category_id.unwrap_or_default();
    if kind == "income" {
        return match id {
            _ if id.starts_with("0101") => "salary",
            _ if id.starts_with("0103") => "freelance",
            "" => match lower(category).as_str() {
                "salary" => "salary",
                "entrepreneurial activities" => "freelance",
                _ => "otherIncome",
            },
            _ => "otherIncome",
        };
    }
    if id.is_empty() {
        return map_expense_by_name(&lower(category));
    }
    let prefix = |p: &str| id.starts_with(p);
    if prefix("0702") {
        "education"
    } else if prefix("10") || prefix("11") {
        "food"
    } else if prefix("19") {
        "transport"
    } else if prefix("17") {
        "housing"
    } else if prefix("18") || prefix("0703") {
        "health"
    } else if prefix("0704") || prefix("09") || prefix("12") || prefix("14") || prefix("21") {
        "leisure"
    } else if prefix("0701") || prefix("02") || prefix("06") || prefix("15") || prefix("16") || prefix("20") {
        "bills"
    } else {
        // Compras (08), transferências a terceiros (05), doações (13) e "Other" (99999999).
        "otherExpense"
    }
}

/// Reserva para quando a transação vem só com o nome (ou sem categoria nenhuma).
fn map_expense_by_name(name: &str) -> &'static str {
    let has = |words: &[&str]| words.iter().any(|word| name.contains(word));
    if has(&["education", "online courses", "university", "school", "kindergarten"]) {
        "education"
    } else if has(&["groceries", "food", "eating out"]) {
        "food"
    } else if has(&["transportation", "taxi", "public transport", "car rental", "automotive", "gas station", "parking"])
    {
        "transport"
    } else if has(&["housing", "rent", "houseware", "utilities", "water", "electricity"]) {
        "housing"
    } else if has(&["health", "dentist", "pharmacy", "hospital", "wellness", "gym"]) {
        "health"
    } else if has(&["leisure", "travel", "tickets", "streaming", "gaming"]) {
        "leisure"
    } else if has(&["telecommunication", "internet", "mobile", "bank fees", "taxes", "insurance"]) {
        "bills"
    } else {
        "otherExpense"
    }
}

/// Como saber se uma transação é saída.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Flow {
    /// Conta corrente: `DEBIT` é saída, `CREDIT` é entrada.
    ByType,
    /// Cartão: o `type` não é confiável (o sandbox manda compras como `CREDIT` negativas, a documentação diz
    /// que compra é positiva). Gasto é o sinal da maioria das transações da conta; o sinal oposto é estorno.
    Card { expense_is_negative: bool },
}

impl Flow {
    pub fn for_account(account_kind: &str, transactions: &[Transaction]) -> Self {
        if account_kind != "CREDIT" {
            return Self::ByType;
        }
        let relevant = transactions.iter().filter(|t| !is_skipped(t));
        let (negative, positive) =
            relevant.fold((0, 0), |(n, p), t| if t.amount < 0.0 { (n + 1, p) } else { (n, p + 1) });
        Self::Card { expense_is_negative: negative >= positive }
    }

    fn is_expense(self, transaction: &Transaction) -> bool {
        match self {
            Self::ByType => transaction.kind != "CREDIT",
            Self::Card { expense_is_negative } => (transaction.amount < 0.0) == expense_is_negative,
        }
    }
}

/// Converte uma transação. `None` quando ela não deve entrar (pendente, valor zero ou movimento interno).
pub fn convert(transaction: &Transaction, flow: Flow) -> Option<ImportedEntry> {
    if transaction.status.as_deref() == Some("PENDING") {
        // A Pluggy mantém o id quando ela é lançada: entra na próxima importação.
        return None;
    }
    if is_skipped(transaction) {
        return None;
    }
    let amount_cents = (transaction.amount.abs() * 100.0).round() as i64;
    if amount_cents == 0 {
        return None;
    }
    let date = parse_date_ms(&transaction.date)?;
    let kind = if flow.is_expense(transaction) { "expense" } else { "income" };
    let mut category = map_category(kind, transaction.category.as_deref(), transaction.category_id.as_deref());
    if category == "otherExpense" || category == "otherIncome" {
        let text = normalize(transaction.description.as_deref().unwrap_or_default());
        category = keyword_category(kind, &text).unwrap_or(category);
    }
    Some(ImportedEntry {
        title: clean_title(transaction.description.as_deref()),
        amount_cents,
        date,
        kind: kind.into(),
        category: category.into(),
        source: "pluggy".into(),
        external_id: transaction.id.clone(),
    })
}

/// Data ISO 8601 em milissegundos. Aceita também só `AAAA-MM-DD`.
pub fn parse_date_ms(text: &str) -> Option<i64> {
    let parsed = OffsetDateTime::parse(text, &Rfc3339)
        .or_else(|_| OffsetDateTime::parse(&format!("{text}T00:00:00Z"), &Rfc3339))
        .ok()?;
    Some((parsed.unix_timestamp_nanos() / 1_000_000) as i64)
}

fn date_from(now: OffsetDateTime) -> String {
    let day = (now - time::Duration::days(HISTORY_DAYS)).date();
    format!("{:04}-{:02}-{:02}", day.year(), u8::from(day.month()), day.day())
}

/// Nome do banco a partir das contas. Usa a conta corrente, porque o cartão costuma vir com o nome do produto
/// ("gold", "Itau Uniclass Mult Visa Signature"). Corta o sufixo depois de " - " e põe maiúscula no que vier todo
/// em minúsculas ("itau" vira "Itau"). Sem conta corrente, usa as outras.
pub fn institution_name(accounts: &[Account]) -> Option<String> {
    let clean = |name: &str| -> Option<String> {
        let name = name.split(" - ").next().unwrap_or_default().trim();
        if name.is_empty() {
            return None;
        }
        if name.chars().any(char::is_uppercase) {
            return Some(name.to_string());
        }
        let mut chars = name.chars();
        chars.next().map(|first| first.to_uppercase().chain(chars).collect())
    };
    let pick = |bank_only: bool| -> Vec<String> {
        let mut names: Vec<String> = Vec::new();
        for account in accounts.iter().filter(|account| !bank_only || account.kind == "BANK") {
            if let Some(name) = account.name.as_deref().and_then(clean)
                && !names.contains(&name)
            {
                names.push(name);
            }
        }
        names
    };
    let names = Some(pick(true)).filter(|names| !names.is_empty()).unwrap_or_else(|| pick(false));
    (!names.is_empty()).then(|| names.join(", "))
}

/// Registro que o importador grava: o `kind` do contrato, o id de origem e o `data`.
#[derive(Debug, Clone, PartialEq)]
pub struct Imported {
    pub kind: &'static str,
    pub external_id: String,
    pub data: Value,
    /// Saldo (reserva, investimento): some quando o dinheiro sai, e aí o registro é apagado.
    pub snapshot: bool,
    /// Sem data de origem: guarda a da primeira importação, para não mudar só porque o dia passou.
    pub keep_first_date: bool,
}

fn cents(amount: f64) -> i64 {
    (amount * 100.0).round() as i64
}

/// Cofrinhos de emergência viram um `reserveMovement` com o saldo de hoje, atualizado a cada importação.
/// O valor não sai da soma dos depósitos e resgates porque o histórico do Open Finance não fecha com o saldo.
/// Só entram os cofrinhos com "emergência" no nome; os outros são de outros objetivos.
pub fn reserve_snapshots(accounts: &[Account], bank: &str, now_ms: i64) -> Vec<Imported> {
    accounts
        .iter()
        .filter_map(|account| account.bank_data.as_ref()?.reserved_balances.as_ref())
        .flatten()
        .filter(|reserve| normalize(reserve.name.as_deref().unwrap_or_default()).contains(" EMERG"))
        .map(|reserve| {
            let amount: f64 = reserve.available_amounts.iter().map(|available| available.amount).sum();
            let name = reserve.name.as_deref().unwrap_or("Reserva").trim();
            Imported {
                kind: "reserveMovement",
                external_id: format!("reserve:{}", reserve.identification),
                data: json!({
                    "amountCents": cents(amount),
                    "date": now_ms,
                    "note": format!("{name} ({bank})"),
                    "source": "pluggy",
                    "externalId": format!("reserve:{}", reserve.identification),
                }),
                snapshot: true,
                keep_first_date: true,
            }
        })
        .collect()
}

/// Modalidade do funnycoins a partir do tipo e subtipo da Pluggy.
pub fn modality(investment: &Investment) -> &'static str {
    let subtype = investment.subtype.as_deref().unwrap_or_default();
    let name = normalize(investment.name.as_deref().unwrap_or_default());
    match (investment.kind.as_deref().unwrap_or_default(), subtype) {
        (_, "CDB") => "cdb",
        (_, "LCI" | "LCA") => "lciLca",
        (_, "TREASURY") if name.contains(" IPCA") => "tesouroIPCA",
        (_, "TREASURY") => "tesouroSelic",
        (_, "REAL_ESTATE_FUND") => "fii",
        (_, "STOCK") => "stocks",
        ("ETF", _) | (_, "ETF") => "etf",
        (_, "PENSION" | "PGBL" | "VGBL") => "pension",
        _ => "other",
    }
}

/// Renda fixa com liquidez diária (a carência acaba no dia da aplicação). É o caso dos cofrinhos do Itaú, que a
/// Pluggy manda como CDB ("APLICACAO COFRINHOS" nas transações).
pub fn is_daily_liquidity(investment: &Investment) -> bool {
    let applied = investment.purchase_date.as_deref().or(investment.issue_date.as_deref()).and_then(parse_date_ms);
    let grace = investment.grace_period_date.as_deref().and_then(parse_date_ms);
    investment.kind.as_deref() == Some("FIXED_INCOME") && matches!((applied, grace), (Some(a), Some(g)) if g <= a)
}

fn due_suffix(investment: &Investment) -> String {
    investment
        .due_date
        .as_deref()
        .and_then(parse_date_ms)
        .and_then(|due| OffsetDateTime::from_unix_timestamp(due / 1000).ok())
        .map(|d| format!(" · vence {:02}/{:02}/{}", d.day(), u8::from(d.month()), d.year()))
        .unwrap_or_default()
}

/// Investimentos ativos e com saldo. Os de liquidez diária viram reserva (`reserveMovement` com o saldo de hoje,
/// como os cofrinhos). Os outros viram `investment`, que no funnycoins é um aporte: valor aplicado
/// (`amountOriginal`) na data da aplicação (`purchaseDate`); sem esses dados, saldo e data da primeira importação.
/// Resgatados ou zerados ficam de fora (e, se já tinham entrado, são apagados).
pub fn investment_snapshots(investments: &[Investment], bank: &str, now_ms: i64) -> Vec<Imported> {
    investments
        .iter()
        .filter(|investment| investment.status.as_deref() != Some("TOTAL_WITHDRAWAL"))
        .filter(|investment| investment.balance.is_some_and(|balance| balance > 0.0))
        .map(|investment| {
            let name =
                format!("{}{}", investment.name.as_deref().unwrap_or("Investimento").trim(), due_suffix(investment));
            if is_daily_liquidity(investment) {
                let external_id = format!("reserve:investment:{}", investment.id);
                return Imported {
                    kind: "reserveMovement",
                    data: json!({
                        "amountCents": cents(investment.balance.unwrap_or_default()),
                        "date": now_ms,
                        "note": format!("Cofrinho {bank}: {name}"),
                        "source": "pluggy",
                        "externalId": external_id,
                    }),
                    external_id,
                    snapshot: true,
                    keep_first_date: true,
                };
            }
            let applied =
                investment.purchase_date.as_deref().or(investment.issue_date.as_deref()).and_then(parse_date_ms);
            let amount = investment.amount_original.filter(|amount| *amount > 0.0).or(investment.balance);
            Imported {
                kind: "investment",
                external_id: format!("investment:{}", investment.id),
                data: json!({
                    "name": name,
                    "modality": modality(investment),
                    "amountCents": cents(amount.unwrap_or_default()),
                    "date": applied.unwrap_or(now_ms),
                    "source": "pluggy",
                    "externalId": format!("investment:{}", investment.id),
                }),
                snapshot: true,
                keep_first_date: applied.is_none(),
            }
        })
        .collect()
}

pub fn record_id(user_id: Uuid, external_id: &str) -> Uuid {
    Uuid::new_v5(&IMPORT_NAMESPACE, format!("pluggy:{user_id}:{external_id}").as_bytes())
}

fn now_ms() -> i64 {
    (OffsetDateTime::now_utc().unix_timestamp_nanos() / 1_000_000) as i64
}

// ---------------------------------------------------------------------------------------------
// Importação
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Default, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct ImportSummary {
    pub created: usize,
    pub updated: usize,
    /// Lançamentos importados antes que uma regra nova passou a deixar de fora (ex.: pagamento de fatura).
    pub removed: usize,
}

fn pluggy_error(error: PluggyError) -> ApiError {
    ApiError::BadGateway(error.to_string())
}

fn pluggy_of(state: &AppState) -> Result<Arc<Pluggy>, ApiError> {
    state.pluggy.clone().ok_or_else(|| ApiError::NotFound("conexão com bancos não está configurada".into()))
}

/// Busca contas e transações do item e grava como `cashEntry`.
///
/// Regras para não estragar o que o usuário fez:
/// - transação nova: cria o registro;
/// - transação que mudou na Pluggy: atualiza o registro só se ele ainda estiver como foi importado
///   (se o usuário editou ou apagou, fica como ele deixou).
pub async fn import_item(
    state: &AppState,
    pluggy: &Pluggy,
    user_id: Uuid,
    item_id: &str,
) -> Result<ImportSummary, ApiError> {
    let item = pluggy.item(item_id).await.map_err(pluggy_error)?;
    let accounts: Vec<Account> = pluggy.accounts(item_id).await.map_err(pluggy_error)?;
    let since = date_from(OffsetDateTime::now_utc());
    let updated_at = now_ms();
    let mut records: Vec<Imported> = Vec::new();
    let mut skipped = Vec::new();
    for account in &accounts {
        let transactions = pluggy.transactions(&account.id, &since).await.map_err(pluggy_error)?;
        let flow = Flow::for_account(&account.kind, &transactions);
        for transaction in &transactions {
            match convert(transaction, flow) {
                Some(entry) => records.push(Imported {
                    kind: "cashEntry",
                    external_id: entry.external_id.clone(),
                    data: serde_json::to_value(&entry).map_err(ApiError::internal)?,
                    snapshot: false,
                    keep_first_date: false,
                }),
                None if is_skipped(transaction) => skipped.push(transaction.id.clone()),
                None => {}
            }
        }
    }
    let bank = institution_name(&accounts).unwrap_or_else(|| item.connector_name());
    records.extend(reserve_snapshots(&accounts, &bank, updated_at));
    // Sem o produto de investimentos (ou com erro nele), segue só com o resto.
    match pluggy.investments(item_id).await {
        Ok(investments) => records.extend(investment_snapshots(&investments, &bank, updated_at)),
        Err(error) => tracing::warn!("investimentos do item {item_id} ficaram de fora: {error}"),
    }
    let snapshot_ids: Vec<String> =
        records.iter().filter(|record| record.snapshot).map(|record| record.external_id.clone()).collect();

    let mut summary = ImportSummary::default();
    let mut tx = state.db.begin().await?;
    let mut seq: i64 = sqlx::query_scalar("SELECT last_seq FROM users WHERE id = $1 FOR UPDATE")
        .bind(user_id)
        .fetch_one(&mut *tx)
        .await?;

    for mut record in records {
        let id = record_id(user_id, &record.external_id);
        let previous: Option<DbJson<Value>> =
            sqlx::query_scalar("SELECT imported FROM bank_transactions WHERE user_id = $1 AND external_id = $2")
                .bind(user_id)
                .bind(&record.external_id)
                .fetch_optional(&mut *tx)
                .await?;
        // Saldo (reserva, investimento) leva a data da primeira importação, para não mudar só porque o dia passou.
        if record.keep_first_date
            && let Some(date) = previous.as_ref().and_then(|old| old.0.get("date").cloned())
        {
            record.data["date"] = date;
        }
        let data = record.data;

        let written = match &previous {
            Some(old) if old.0 == data => continue,
            None => sqlx::query(
                "INSERT INTO records (user_id, id, kind, updated_at, deleted_at, data, seq)
                 VALUES ($1, $2, $3, $4, NULL, $5, $6) ON CONFLICT (user_id, id) DO NOTHING",
            )
            .bind(user_id)
            .bind(id)
            .bind(record.kind)
            .bind(updated_at)
            .bind(DbJson(&data))
            .bind(seq + 1)
            .execute(&mut *tx)
            .await?
            .rows_affected(),
            Some(old) => sqlx::query(
                "UPDATE records SET data = $3, updated_at = GREATEST(updated_at + 1, $4), seq = $5
                 WHERE user_id = $1 AND id = $2 AND deleted_at IS NULL AND data = $6",
            )
            .bind(user_id)
            .bind(id)
            .bind(DbJson(&data))
            .bind(updated_at)
            .bind(seq + 1)
            .bind(DbJson(&old.0))
            .execute(&mut *tx)
            .await?
            .rows_affected(),
        };
        if written == 1 {
            seq += 1;
            if previous.is_none() { summary.created += 1 } else { summary.updated += 1 }
        }

        sqlx::query(
            "INSERT INTO bank_transactions (user_id, external_id, item_id, record_id, imported)
             VALUES ($1, $2, $3, $4, $5)
             ON CONFLICT (user_id, external_id) DO UPDATE SET imported = EXCLUDED.imported",
        )
        .bind(user_id)
        .bind(&record.external_id)
        .bind(item_id)
        .bind(id)
        .bind(DbJson(&data))
        .execute(&mut *tx)
        .await?;
    }

    // Reserva ou investimento que sumiu da Pluggy (resgatado): também é apagado.
    let gone: Vec<String> = sqlx::query_scalar(
        "SELECT external_id FROM bank_transactions
         WHERE user_id = $1 AND item_id = $2 AND (external_id LIKE 'reserve:%' OR external_id LIKE 'investment:%')
           AND NOT (external_id = ANY($3))",
    )
    .bind(user_id)
    .bind(item_id)
    .bind(&snapshot_ids)
    .fetch_all(&mut *tx)
    .await?;
    skipped.extend(gone);

    // Já importado e agora deixado de fora: apaga (marcando deletedAt) se o usuário não mexeu no lançamento.
    for external_id in skipped {
        let removed = sqlx::query(
            "UPDATE records r SET deleted_at = $3, updated_at = GREATEST(r.updated_at + 1, $3), seq = $4
             FROM bank_transactions b
             WHERE b.user_id = $1 AND b.external_id = $2 AND r.user_id = b.user_id AND r.id = b.record_id
               AND r.deleted_at IS NULL AND r.data = b.imported",
        )
        .bind(user_id)
        .bind(&external_id)
        .bind(updated_at)
        .bind(seq + 1)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if removed == 1 {
            seq += 1;
            summary.removed += 1;
        }
    }

    sqlx::query("UPDATE users SET last_seq = $2 WHERE id = $1").bind(user_id).bind(seq).execute(&mut *tx).await?;
    sqlx::query(
        "UPDATE bank_items SET status = $3, connector_name = $4, institution = $5, last_synced_at = now()
         WHERE item_id = $1 AND user_id = $2",
    )
    .bind(item_id)
    .bind(user_id)
    .bind(item.status.as_deref().unwrap_or("UPDATED"))
    .bind(item.connector_name())
    .bind(institution_name(&accounts))
    .execute(&mut *tx)
    .await?;
    tx.commit().await?;
    Ok(summary)
}

// ---------------------------------------------------------------------------------------------
// Rotas
// ---------------------------------------------------------------------------------------------

#[derive(Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ConnectTokenRequest {
    /// Para reconectar um banco que pediu nova autorização.
    #[serde(default)]
    item_id: Option<String>,
}

async fn owned_item(state: &AppState, user_id: Uuid, item_id: &str) -> Result<(), ApiError> {
    let found: Option<String> =
        sqlx::query_scalar("SELECT item_id FROM bank_items WHERE item_id = $1 AND user_id = $2")
            .bind(item_id)
            .bind(user_id)
            .fetch_optional(&state.db)
            .await?;
    found.map(|_| ()).ok_or_else(|| ApiError::NotFound("banco conectado não encontrado".into()))
}

pub async fn connect_token(
    State(state): State<AppState>,
    user: AuthUser,
    body: Option<Json<ConnectTokenRequest>>,
) -> Result<Json<Value>, ApiError> {
    let pluggy = pluggy_of(&state)?;
    let request = body.map(|Json(body)| body).unwrap_or_default();
    if let Some(item_id) = &request.item_id {
        owned_item(&state, user.id, item_id).await?;
    }
    let token = pluggy.connect_token(&user.id.to_string(), request.item_id.as_deref()).await.map_err(pluggy_error)?;
    Ok(Json(json!({ "accessToken": token })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RegisterItemRequest {
    item_id: String,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
pub struct BankItem {
    item_id: String,
    connector_name: String,
    /// Banco de verdade (nome das contas), como "Mercado Pago". `null` antes da primeira importação.
    institution: Option<String>,
    status: String,
    /// Milissegundos. `null` antes da primeira importação.
    last_synced_at: Option<i64>,
}

/// Colunas de `BankItem`. Macro para poder montar a consulta com `concat!`, sem SQL dinâmico.
macro_rules! item_columns {
    () => {
        "item_id, connector_name, institution, status, (EXTRACT(EPOCH FROM last_synced_at) * 1000)::BIGINT AS last_synced_at"
    };
}

async fn load_item(state: &AppState, item_id: &str) -> Result<BankItem, ApiError> {
    Ok(sqlx::query_as(concat!("SELECT ", item_columns!(), " FROM bank_items WHERE item_id = $1"))
        .bind(item_id)
        .fetch_one(&state.db)
        .await?)
}

/// Registra o banco que o widget acabou de conectar e faz a primeira importação.
pub async fn register_item(
    State(state): State<AppState>,
    user: AuthUser,
    Json(request): Json<RegisterItemRequest>,
) -> Result<Json<Value>, ApiError> {
    let pluggy = pluggy_of(&state)?;
    let not_found = || ApiError::NotFound("banco conectado não encontrado".into());
    let item = match pluggy.item(&request.item_id).await {
        Ok(item) => item,
        Err(error) if error.is_not_found() => return Err(not_found()),
        Err(error) => return Err(pluggy_error(error)),
    };
    // O connect token leva o id do usuário. Um item de outra pessoa (ou criado fora do funnycoins) não entra.
    if item.client_user_id.as_deref() != Some(user.id.to_string().as_str()) {
        return Err(not_found());
    }
    let inserted = sqlx::query(
        "INSERT INTO bank_items (item_id, user_id, connector_name, status) VALUES ($1, $2, $3, $4)
         ON CONFLICT (item_id) DO UPDATE SET status = EXCLUDED.status WHERE bank_items.user_id = EXCLUDED.user_id",
    )
    .bind(&item.id)
    .bind(user.id)
    .bind(item.connector_name())
    .bind(item.status.as_deref().unwrap_or("UPDATING"))
    .execute(&state.db)
    .await?
    .rows_affected();
    if inserted == 0 {
        return Err(not_found());
    }
    let imported = import_item(&state, &pluggy, user.id, &item.id).await?;
    Ok(Json(json!({ "item": load_item(&state, &item.id).await?, "imported": imported })))
}

pub async fn list_items(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let items: Vec<BankItem> =
        sqlx::query_as(concat!("SELECT ", item_columns!(), " FROM bank_items WHERE user_id = $1 ORDER BY created_at"))
            .bind(user.id)
            .fetch_all(&state.db)
            .await?;
    Ok(Json(json!({ "items": items })))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BankAccountView {
    pub id: String,
    pub item_id: String,
    pub institution: String,
    pub name: String,
    pub kind: String,
    pub number: Option<String>,
    pub balance_cents: i64,
    pub credit_limit_cents: Option<i64>,
    pub available_credit_limit_cents: Option<i64>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct UnavailableBank {
    pub item_id: String,
    pub institution: String,
}

/// Lista contas e cartões dos bancos conectados com saldo/fatura e limite.
pub async fn list_accounts(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let pluggy = pluggy_of(&state)?;
    let items: Vec<BankItem> =
        sqlx::query_as(concat!("SELECT ", item_columns!(), " FROM bank_items WHERE user_id = $1 ORDER BY created_at"))
            .bind(user.id)
            .fetch_all(&state.db)
            .await?;
    let mut accounts = Vec::new();
    let mut unavailable = Vec::new();
    for item in items {
        let institution = item.institution.unwrap_or(item.connector_name);
        let Ok(list) = pluggy.accounts(&item.item_id).await else {
            unavailable.push(UnavailableBank { item_id: item.item_id, institution });
            continue;
        };
        if list.is_empty() {
            unavailable.push(UnavailableBank { item_id: item.item_id, institution });
            continue;
        }
        for account in list {
            let credit_limit_cents = account.credit_data.as_ref().and_then(|c| c.credit_limit).map(cents);
            let available_credit_limit_cents =
                account.credit_data.as_ref().and_then(|c| c.available_credit_limit).map(cents);
            accounts.push(BankAccountView {
                id: account.id,
                item_id: item.item_id.clone(),
                institution: institution.clone(),
                name: account.name.unwrap_or_else(|| {
                    if account.kind == "CREDIT" { "Cartão".into() } else { "Conta".into() }
                }),
                kind: account.kind,
                number: account.number,
                balance_cents: account.balance.map(cents).unwrap_or(0),
                credit_limit_cents,
                available_credit_limit_cents,
            });
        }
    }
    Ok(Json(json!({ "accounts": accounts, "unavailable": unavailable })))
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BillCategoryTotal {
    pub category: String,
    pub amount_cents: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardBillEntry {
    /// "YYYY-MM"
    pub month: String,
    /// "YYYY-MM-DD" (para faturas fechadas/pagas)
    pub due_date: Option<String>,
    pub amount_cents: i64,
    /// "paid" | "closed" | "open" | "projected"
    pub status: String,
    pub categories: Vec<BillCategoryTotal>,
}

fn tx_expense_category(tx: &Transaction) -> &'static str {
    let mut category = map_category("expense", tx.category.as_deref(), tx.category_id.as_deref());
    if category == "otherExpense" {
        let text = normalize(tx.description.as_deref().unwrap_or_default());
        category = keyword_category("expense", &text).unwrap_or(category);
    }
    category
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CardBillsView {
    pub account_id: String,
    pub item_id: String,
    pub institution: String,
    pub name: String,
    pub number: Option<String>,
    pub bills: Vec<CardBillEntry>,
}

fn next_month_key(ym: &str) -> Option<String> {
    let mut parts = ym.split('-');
    let year: i32 = parts.next()?.parse().ok()?;
    let month: u32 = parts.next()?.parse().ok()?;
    if month == 12 { Some(format!("{:04}-01", year + 1)) } else { Some(format!("{year:04}-{:02}", month + 1)) }
}

/// Combina faturas fechadas (`GET /bills`) com cobranças pós-fechamento, parcelas futuras (`PENDING`)
/// e detalhamento por categoria.
pub fn build_card_monthly_bills(bills: &[Bill], txs: &[Transaction]) -> Vec<CardBillEntry> {
    let mut by_month: BTreeMap<String, CardBillEntry> = BTreeMap::new();
    let mut bill_id_to_month: HashMap<&str, String> = HashMap::new();
    let mut closing_windows: Vec<(String, String)> = Vec::new();
    let mut latest: Option<(String, String, Option<String>)> = None; // (due_day, due_month, closing_day)

    for bill in bills {
        let Some(due_raw) = bill.due_date.as_deref() else { continue };
        if due_raw.len() < 7 {
            continue;
        }
        let month = due_raw[..7].to_string();
        let due_day = if due_raw.len() >= 10 { due_raw[..10].to_string() } else { format!("{month}-01") };
        let closing_day = bill
            .bill_closing_date
            .as_deref()
            .filter(|d| d.len() >= 10)
            .map(|d| d[..10].to_string());
        let amount_cents = cents(bill.total_amount.unwrap_or(0.0).max(0.0));
        let paid_cents: i64 = bill.payments.iter().filter_map(|p| p.amount).map(cents).sum();
        let status = if amount_cents == 0 || paid_cents + 1 >= amount_cents { "paid" } else { "closed" };

        bill_id_to_month.insert(bill.id.as_str(), month.clone());
        if let Some(close_day) = &closing_day {
            closing_windows.push((close_day.clone(), month.clone()));
        }

        let entry = CardBillEntry {
            month: month.clone(),
            due_date: Some(due_day.clone()),
            amount_cents,
            status: status.to_string(),
            categories: Vec::new(),
        };
        by_month.insert(month.clone(), entry);

        if latest.as_ref().is_none_or(|(prev_due, _, _)| due_day > *prev_due) {
            latest = Some((due_day, month, closing_day));
        }
    }

    closing_windows.sort_by(|a, b| a.0.cmp(&b.0));

    let last_due_month = latest.as_ref().map(|(_, m, _)| m.clone());
    let last_closing_day = latest.as_ref().and_then(|(_, _, c)| c.clone());
    let open_month = last_due_month.as_deref().and_then(next_month_key);

    let mut projected: BTreeMap<String, i64> = BTreeMap::new();
    let mut categories_by_month: BTreeMap<String, BTreeMap<&'static str, i64>> = BTreeMap::new();

    for tx in txs {
        if is_skipped(tx) || tx.amount <= 0.0 || tx.date.len() < 10 {
            continue;
        }
        let tx_day = &tx.date[..10];
        let tx_month = &tx.date[..7];
        let tx_cents = cents(tx.amount);

        let from_bill_id = tx
            .credit_card_metadata
            .as_ref()
            .and_then(|m| m.bill_id.as_deref())
            .and_then(|id| bill_id_to_month.get(id))
            .cloned();

        let target = if let Some(month) = from_bill_id {
            Some(month)
        } else if let Some(last_m) = last_due_month.as_deref() {
            if tx_month > last_m {
                Some(tx_month.to_string())
            } else if last_closing_day.as_deref().is_some_and(|close_day| tx_day > close_day) {
                open_month.clone()
            } else if let Some((_, win_month)) = closing_windows.iter().find(|(win_close, _)| tx_day <= win_close.as_str()) {
                Some(win_month.clone())
            } else if by_month.contains_key(tx_month) {
                Some(tx_month.to_string())
            } else {
                None
            }
        } else if tx.status.as_deref() == Some("PENDING") {
            Some(tx_month.to_string())
        } else {
            None
        };

        if let Some(month) = target {
            if !by_month.contains_key(&month) {
                *projected.entry(month.clone()).or_default() += tx_cents;
            }
            if tx_cents > 0 {
                *categories_by_month.entry(month).or_default().entry(tx_expense_category(tx)).or_default() += tx_cents;
            }
        }
    }

    for (month, amount_cents) in projected {
        if by_month.contains_key(&month) || amount_cents <= 0 {
            continue;
        }
        let status = if open_month.as_deref() == Some(month.as_str()) { "open" } else { "projected" };
        by_month.insert(
            month.clone(),
            CardBillEntry { month, due_date: None, amount_cents, status: status.into(), categories: Vec::new() },
        );
    }

    for (month, entry) in &mut by_month {
        if let Some(cats) = categories_by_month.remove(month) {
            let mut list: Vec<BillCategoryTotal> = cats
                .into_iter()
                .map(|(category, amount_cents)| BillCategoryTotal { category: category.into(), amount_cents })
                .collect();
            list.sort_by(|a, b| b.amount_cents.cmp(&a.amount_cents).then_with(|| a.category.cmp(&b.category)));
            entry.categories = list;
        }
    }

    by_month.into_values().collect()
}

/// Lista faturas fechadas e projeções mensais de todos os cartões de crédito conectados.
pub async fn list_bills(State(state): State<AppState>, user: AuthUser) -> Result<Json<Value>, ApiError> {
    let pluggy = pluggy_of(&state)?;
    let items: Vec<BankItem> =
        sqlx::query_as(concat!("SELECT ", item_columns!(), " FROM bank_items WHERE user_id = $1 ORDER BY created_at"))
            .bind(user.id)
            .fetch_all(&state.db)
            .await?;
    let from = date_from(OffsetDateTime::now_utc());
    let mut cards = Vec::new();
    for item in items {
        let Ok(list) = pluggy.accounts(&item.item_id).await else { continue };
        let institution = item.institution.unwrap_or(item.connector_name);
        for account in list.into_iter().filter(|a| a.kind == "CREDIT") {
            let bills = pluggy.bills(&account.id).await.unwrap_or_default();
            let txs = pluggy.transactions(&account.id, &from).await.unwrap_or_default();
            cards.push(CardBillsView {
                account_id: account.id,
                item_id: item.item_id.clone(),
                institution: institution.clone(),
                name: account.name.unwrap_or_else(|| "Cartão".into()),
                number: account.number,
                bills: build_card_monthly_bills(&bills, &txs),
            });
        }
    }
    Ok(Json(json!({ "cards": cards })))
}

pub async fn refresh_item(
    State(state): State<AppState>,
    user: AuthUser,
    Path(item_id): Path<String>,
) -> Result<Json<Value>, ApiError> {
    let pluggy = pluggy_of(&state)?;
    owned_item(&state, user.id, &item_id).await?;
    let imported = import_item(&state, &pluggy, user.id, &item_id).await?;
    Ok(Json(json!({ "item": load_item(&state, &item_id).await?, "imported": imported })))
}

pub async fn delete_item(
    State(state): State<AppState>,
    user: AuthUser,
    Path(item_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    let pluggy = pluggy_of(&state)?;
    owned_item(&state, user.id, &item_id).await?;
    pluggy.delete_item(&item_id).await.map_err(pluggy_error)?;
    sqlx::query("DELETE FROM bank_items WHERE item_id = $1").bind(&item_id).execute(&state.db).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Ao excluir a conta: apaga os itens na Pluggy (revoga os consentimentos). Falhas só vão para o log.
pub async fn forget_user_items(state: &AppState, user_id: Uuid) {
    let Some(pluggy) = state.pluggy.clone() else { return };
    let items: Vec<String> = match sqlx::query_scalar("SELECT item_id FROM bank_items WHERE user_id = $1")
        .bind(user_id)
        .fetch_all(&state.db)
        .await
    {
        Ok(items) => items,
        Err(error) => return tracing::warn!("não deu para listar os bancos do usuário: {error}"),
    };
    for item_id in items {
        if let Err(error) = pluggy.delete_item(&item_id).await {
            tracing::warn!("não deu para apagar o item {item_id} na Pluggy: {error}");
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Webhook
// ---------------------------------------------------------------------------------------------

/// Confere `X-Pluggy-Signature: t=<unix>,v1=<hex>`: HMAC-SHA256 de `<t>.<corpo>` com o segredo inteiro.
pub fn verify_signature(secret: &str, header: Option<&str>, body: &[u8], now_unix: i64) -> bool {
    let Some(header) = header else { return false };
    let mut timestamp = None;
    let mut signatures = Vec::new();
    for part in header.split(',') {
        match part.trim().split_once('=') {
            Some(("t", value)) => timestamp = value.parse::<i64>().ok(),
            Some(("v1", value)) => signatures.extend(hex::decode(value).ok()),
            _ => {}
        }
    }
    let Some(timestamp) = timestamp else { return false };
    if (now_unix - timestamp).abs() > 5 * 60 {
        return false;
    }
    signatures.iter().any(|signature| {
        let Ok(mut mac) = Hmac::<Sha256>::new_from_slice(secret.as_bytes()) else { return false };
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(body);
        mac.verify_slice(signature).is_ok()
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WebhookEvent {
    event: String,
    #[serde(default)]
    item_id: Option<String>,
}

pub async fn webhook(State(state): State<AppState>, headers: HeaderMap, body: Bytes) -> Result<StatusCode, ApiError> {
    let pluggy = pluggy_of(&state)?;
    if let Some(secret) = &pluggy.config.webhook_secret {
        let header = headers.get("x-pluggy-signature").and_then(|value| value.to_str().ok());
        if !verify_signature(secret, header, &body, OffsetDateTime::now_utc().unix_timestamp()) {
            return Err(ApiError::Unauthorized);
        }
    }
    let Ok(event) = serde_json::from_slice::<WebhookEvent>(&body) else {
        return Err(ApiError::BadRequest("aviso inválido".into()));
    };
    let Some(item_id) = event.item_id else { return Ok(StatusCode::OK) };
    let user_id: Option<Uuid> = sqlx::query_scalar("SELECT user_id FROM bank_items WHERE item_id = $1")
        .bind(&item_id)
        .fetch_optional(&state.db)
        .await?;
    // Item que não conhecemos (ainda não registrado ou já desconectado): só confirma o recebimento.
    let Some(user_id) = user_id else { return Ok(StatusCode::OK) };

    match event.event.as_str() {
        "item/deleted" => {
            sqlx::query("DELETE FROM bank_items WHERE item_id = $1").bind(&item_id).execute(&state.db).await?;
        }
        "item/error" | "item/waiting_user_action" | "item/waiting_user_input" | "item/login_succeeded" => {
            if let Ok(item) = pluggy.item(&item_id).await {
                sqlx::query("UPDATE bank_items SET status = $2 WHERE item_id = $1")
                    .bind(&item_id)
                    .bind(item.status.as_deref().unwrap_or("OUTDATED"))
                    .execute(&state.db)
                    .await?;
            }
        }
        "item/created" | "item/updated" | "transactions/created" | "transactions/updated" => {
            let task_state = state.clone();
            let task = tokio::spawn(async move {
                if let Err(error) = import_item(&task_state, &pluggy, user_id, &item_id).await {
                    tracing::warn!("importação do item {item_id} falhou: {error}");
                }
            });
            // Espera um pouco para os casos rápidos; se demorar, a importação continua em segundo plano.
            let _ = tokio::time::timeout(WEBHOOK_WAIT, task).await;
        }
        _ => {}
    }
    Ok(StatusCode::OK)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn transaction(kind: &str, amount: f64, category: Option<&str>, category_id: Option<&str>) -> Transaction {
        Transaction {
            id: "tx-1".into(),
            date: "2026-11-20T03:00:00.000Z".into(),
            description: Some("  PADARIA DO ZE  ".into()),
            amount,
            kind: kind.into(),
            status: Some("POSTED".into()),
            category: category.map(String::from),
            category_id: category_id.map(String::from),
            credit_card_metadata: None,
        }
    }

    fn bank(transaction: &Transaction) -> Option<ImportedEntry> {
        convert(transaction, Flow::ByType)
    }

    #[test]
    fn converte_gasto_em_centavos_e_milissegundos() {
        let entry = bank(&transaction("DEBIT", -42.355, Some("Eating out"), Some("11010000"))).unwrap();
        assert_eq!(entry.title, "PADARIA DO ZE");
        assert_eq!(entry.amount_cents, 4236);
        assert_eq!(entry.kind, "expense");
        assert_eq!(entry.category, "food");
        assert_eq!(entry.date, 1_795_143_600_000);
        assert_eq!(entry.source, "pluggy");
    }

    #[test]
    fn credito_vira_entrada_e_salario_e_reconhecido() {
        let entry = bank(&transaction("CREDIT", 8500.0, Some("Salary"), Some("01010000"))).unwrap();
        assert_eq!((entry.kind.as_str(), entry.category.as_str(), entry.amount_cents), ("income", "salary", 850_000));
        let pix = bank(&transaction("CREDIT", 50.0, Some("Transfer - PIX"), Some("05070000"))).unwrap();
        assert_eq!(pix.category, "otherIncome");
    }

    #[test]
    fn mapeia_as_categorias_de_gasto_pelo_codigo() {
        // Códigos e nomes reais de GET /categories.
        let cases = [
            ("17010000", "housing"),      // Rent
            ("17020003", "housing"),      // Utilities > Gas
            ("10000000", "food"),         // Groceries
            ("11020000", "food"),         // Food delivery
            ("19030000", "transport"),    // Car rental
            ("19050001", "transport"),    // Gas stations
            ("18020000", "health"),       // Pharmacy
            ("07030001", "health"),       // Gyms and fitness centers
            ("07020002", "education"),    // University
            ("07040003", "leisure"),      // Cinema, theater and concerts
            ("09020000", "leisure"),      // Video streaming
            ("12010000", "leisure"),      // Airport and airlines
            ("07010003", "bills"),        // TV
            ("16010000", "bills"),        // Account fees
            ("200300000", "bills"),       // Health insurance
            ("02020000", "bills"),        // Interests charged
            ("05080000", "otherExpense"), // Transfer - TED
            ("08040000", "otherExpense"), // Clothing
            ("99999999", "otherExpense"), // Other
        ];
        for (id, expected) in cases {
            assert_eq!(map_category("expense", Some("ignorado"), Some(id)), expected, "{id}");
        }
        assert_eq!(map_category("income", None, Some("01010000")), "salary");
        assert_eq!(map_category("income", None, Some("01030000")), "freelance");
        assert_eq!(map_category("income", None, Some("05070000")), "otherIncome");
    }

    #[test]
    fn sem_codigo_mapeia_pelo_nome() {
        let cases = [
            ("Rent", "housing"),
            ("Car rental", "transport"),
            ("Electricity", "housing"),
            ("Food delivery", "food"),
            ("Pharmacy", "health"),
            ("Online Courses", "education"),
            ("Video streaming", "leisure"),
            ("Mobile", "bills"),
            ("Transfer - TED", "otherExpense"),
        ];
        for (name, expected) in cases {
            assert_eq!(map_category("expense", Some(name), None), expected, "{name}");
        }
        assert_eq!(map_category("expense", None, None), "otherExpense");
        assert_eq!(map_category("income", None, None), "otherIncome");
        assert_eq!(map_category("income", Some("Entrepreneurial activities"), None), "freelance");
    }

    #[test]
    fn categoriza_pelo_texto_quando_a_pluggy_nao_categoriza() {
        // Textos reais (MeuPluggy, Nubank/Itaú/Mercado Pago) que vieram sem categoria.
        let cases = [
            ("Compra no débito|IFD*PIZZARIA PAGANUCCI", "food"),
            ("Compra no débito|LUIZ TONIN FRANCA 09", "food"),
            ("Compra no débito|SAVEGNAGO LOJA 11 FRAN", "food"),
            ("Compra no débito|SAMS FRANCA", "food"),
            ("BURGER KING", "food"),
            ("UBER EATS", "food"),
            ("UBER *TRIP", "transport"),
            ("GAS STATION MARIO ROBE", "transport"),
            ("DROGARIA SAO PAULO SA", "health"),
            ("IRONBERG SP", "health"),
            ("MOVIECOM FRANCA SHOPPI", "leisure"),
            ("VELOX TICKETS", "leisure"),
            ("Pagamento de conta BANCO HYUNDAI CAPITAL BRASIL S A", "bills"),
            ("CONDOMINIO EDIFICIO SOLAR", "housing"),
        ];
        for (text, expected) in cases {
            assert_eq!(keyword_category("expense", &normalize(text)), Some(expected), "{text}");
        }
        // Não casa no meio de palavra nem com nome de pessoa.
        for text in ["MERCADOLIVRE", "MARLENE ROSE DE LACERDA OLIVEIRA", "TIMOTEO", "OITO", "PETZ FRANCA"] {
            assert_eq!(keyword_category("expense", &normalize(text)), None, "{text}");
        }
        let salary = "NOVA COOP DE TRABALHO DOS PROF EM TECN E GESTAO";
        assert_eq!(keyword_category("income", &normalize(salary)), Some("salary"));
        assert_eq!(keyword_category("income", &normalize("Salário GLOBO COMUNICAÇÃO")), Some("salary"));
        assert_eq!(keyword_category("income", &normalize("Transferência Recebida|FULANO")), None);

        // Na conversão: sem categoria da Pluggy, vale o texto; com categoria, vale a da Pluggy.
        let mut ifood = transaction("DEBIT", -40.0, None, None);
        ifood.description = Some("Compra no débito|IFD*IFOOD CLUB".into());
        assert_eq!(bank(&ifood).unwrap().category, "food");
        ifood.category_id = Some("18020000".into());
        assert_eq!(bank(&ifood).unwrap().category, "health");
    }

    #[test]
    fn pagamento_de_fatura_sem_categoria_fica_de_fora() {
        for text in ["Pagamento de fatura", "Pagamento de fatura cartão de crédito", "PAGTO FATURA CARTAO VISA"] {
            let mut payment = transaction("DEBIT", -900.0, None, None);
            payment.description = Some(text.into());
            assert!(bank(&payment).is_none(), "{text}");
        }
    }

    #[test]
    fn cofrinho_de_emergencia_vira_reserva_com_o_saldo() {
        // Como o Mercado Pago real manda em bankData.reservedBalances.
        let account: Account = serde_json::from_value(json!({
            "id": "c", "type": "BANK", "name": "Mercado Pago",
            "bankData": { "reservedBalances": [
                { "name": "Cofrinho da virada", "identification": "r1", "availableAmounts": [{ "amount": 0 }] },
                { "name": "Emergências", "identification": "r2", "availableAmounts": [{ "amount": 6650.58 }] },
            ]}
        }))
        .unwrap();
        let card: Account = serde_json::from_value(json!({ "id": "k", "type": "CREDIT", "name": "x" })).unwrap();
        let snapshots = reserve_snapshots(&[account, card], "Mercado Pago", 1000);
        assert_eq!(snapshots.len(), 1);
        assert_eq!(snapshots[0].kind, "reserveMovement");
        assert_eq!(snapshots[0].external_id, "reserve:r2");
        assert_eq!(snapshots[0].data["amountCents"], 665_058);
        assert_eq!(snapshots[0].data["note"], "Emergências (Mercado Pago)");
    }

    #[test]
    fn investimentos_viram_investment_com_o_saldo() {
        let list: Vec<Investment> = serde_json::from_value(json!([
            // Campos como vieram do Itaú real: date é o dia do saldo, purchaseDate é a aplicação.
            { "id": "i1", "name": "CDB - ITAU UNIBANCO S.A.", "type": "FIXED_INCOME", "subtype": "CDB",
              "balance": 1520.84, "amountOriginal": 1500, "date": "2026-11-26T00:00:00.000Z",
              "purchaseDate": "2026-10-05T03:00:00.000Z", "dueDate": "2031-09-09T03:00:00.000Z", "status": "ACTIVE" },
            { "id": "i2", "name": "Tesouro IPCA+ 2035", "type": "FIXED_INCOME", "subtype": "TREASURY", "balance": 10.0 },
            { "id": "i3", "name": "Resgatado", "type": "FIXED_INCOME", "subtype": "CDB", "balance": 0.0 },
            { "id": "i4", "name": "Fundo", "type": "MUTUAL_FUND", "balance": 5.0, "status": "TOTAL_WITHDRAWAL" },
        ]))
        .unwrap();
        let snapshots = investment_snapshots(&list, "Itau", 1000);
        assert_eq!(snapshots.len(), 2);
        let cdb = &snapshots[0].data;
        assert_eq!(cdb["name"], "CDB - ITAU UNIBANCO S.A. · vence 09/09/2031");
        assert_eq!((cdb["modality"].as_str(), cdb["amountCents"].as_i64()), (Some("cdb"), Some(150_000)));
        assert_eq!(cdb["date"], parse_date_ms("2026-10-05T03:00:00Z").unwrap());
        assert!(!snapshots[0].keep_first_date);
        // Sem valor aplicado nem data da aplicação: saldo e data da primeira importação.
        assert_eq!(snapshots[1].data["modality"], "tesouroIPCA");
        assert_eq!(
            (snapshots[1].data["amountCents"].as_i64(), snapshots[1].data["date"].as_i64()),
            (Some(1000), Some(1000))
        );
        assert!(snapshots[1].keep_first_date);
    }

    #[test]
    fn renda_fixa_com_liquidez_diaria_vira_reserva() {
        // Cofrinho do Itaú real: CDB com a carência acabando no dia da aplicação.
        let list: Vec<Investment> = serde_json::from_value(json!([
            { "id": "c1", "name": "CDB - ITAU UNIBANCO S.A.", "type": "FIXED_INCOME", "subtype": "CDB",
              "balance": 7104.72, "amountOriginal": 7015.66, "purchaseDate": "2026-10-08T03:00:00.000Z",
              "gracePeriodDate": "2026-10-08T03:00:00.000Z", "dueDate": "2031-09-12T03:00:00.000Z", "status": "ACTIVE" },
            { "id": "c2", "name": "CDB com carência", "type": "FIXED_INCOME", "subtype": "CDB", "balance": 100.0,
              "purchaseDate": "2026-10-08T03:00:00.000Z", "gracePeriodDate": "2027-10-08T03:00:00.000Z" },
            { "id": "c3", "name": "Fundo", "type": "MUTUAL_FUND", "balance": 100.0,
              "purchaseDate": "2026-10-08T03:00:00.000Z", "gracePeriodDate": "2026-10-08T03:00:00.000Z" },
        ]))
        .unwrap();
        let snapshots = investment_snapshots(&list, "Itau", 1000);
        let kinds: Vec<&str> = snapshots.iter().map(|s| s.kind).collect();
        assert_eq!(kinds, ["reserveMovement", "investment", "investment"]);
        let reserve = &snapshots[0];
        assert_eq!(reserve.external_id, "reserve:investment:c1");
        assert_eq!(reserve.data["amountCents"], 710_472, "reserva vale o saldo de hoje");
        assert_eq!(reserve.data["note"], "Cofrinho Itau: CDB - ITAU UNIBANCO S.A. · vence 12/09/2031");
        assert!(reserve.keep_first_date);
    }

    #[test]
    fn guardar_e_tirar_do_cofrinho_nao_e_gasto_nem_ganho() {
        for text in ["Dinheiro reservado Emergências", "Dinheiro retirado Emergências"] {
            let mut movement = transaction("DEBIT", -100.0, None, None);
            movement.description = Some(text.into());
            assert!(bank(&movement).is_none(), "{text}");
        }
    }

    #[test]
    fn limpa_o_titulo() {
        assert_eq!(clean_title(Some("Compra no débito|PANIFICADORA STATION")), "PANIFICADORA STATION");
        assert_eq!(
            clean_title(Some("Transferência enviada pelo Pix|FULANO DE TAL")),
            "Transferência enviada pelo Pix · FULANO DE TAL"
        );
        assert_eq!(clean_title(Some("  LUIZ TONIN   FRANCA 09 ")), "LUIZ TONIN FRANCA 09");
        assert_eq!(clean_title(Some("Rendimentos|")), "Rendimentos");
        assert_eq!(clean_title(Some("|")), "Transação do banco");
        assert_eq!(clean_title(None), "Transação do banco");
    }

    #[test]
    fn no_cartao_gasto_e_o_sinal_da_maioria() {
        // Como no sandbox da Pluggy: compras chegam como CREDIT com valor negativo.
        let mut purchases: Vec<Transaction> =
            (0..3).map(|_| transaction("CREDIT", -55.9, Some("Video streaming"), Some("09020000"))).collect();
        let refund = transaction("DEBIT", 55.9, Some("Video streaming"), Some("09020000"));
        let payment = transaction("DEBIT", 900.0, Some("Credit card payment"), Some("05100000"));
        purchases.extend([refund.clone(), payment.clone(), payment.clone(), payment]);
        let flow = Flow::for_account("CREDIT", &purchases);
        assert_eq!(flow, Flow::Card { expense_is_negative: true });
        assert_eq!(convert(&purchases[0], flow).unwrap().kind, "expense");
        assert_eq!(convert(&refund, flow).unwrap().kind, "income");

        // Como diz a documentação: compra positiva.
        let docs = vec![transaction("DEBIT", 30.0, None, None), transaction("DEBIT", 12.0, None, None)];
        let flow = Flow::for_account("CREDIT", &docs);
        assert_eq!(flow, Flow::Card { expense_is_negative: false });
        assert_eq!(convert(&docs[0], flow).unwrap().kind, "expense");

        assert_eq!(Flow::for_account("BANK", &docs), Flow::ByType);
    }

    #[test]
    fn deixa_de_fora_pendentes_e_movimentos_internos() {
        let mut pending = transaction("DEBIT", -10.0, None, None);
        pending.status = Some("PENDING".into());
        assert!(bank(&pending).is_none());
        assert!(bank(&transaction("DEBIT", -900.0, Some("Credit card payment"), None)).is_none());
        assert!(bank(&transaction("DEBIT", -900.0, Some("Same person transfer - PIX"), None)).is_none());
        assert!(bank(&transaction("DEBIT", -900.0, Some("Investments"), None)).is_none());
        assert!(bank(&transaction("DEBIT", -900.0, Some("Fixed income"), Some("03020000"))).is_none());
        assert!(bank(&transaction("DEBIT", -900.0, Some("x"), Some("05100000"))).is_none());
        assert!(
            bank(&transaction("CREDIT", 9.0, Some("Proceeds interests and dividends"), Some("03060000"))).is_some()
        );
        assert!(bank(&transaction("DEBIT", 0.001, None, None)).is_none());
        let mut no_title = transaction("DEBIT", -1.0, None, None);
        no_title.description = None;
        assert_eq!(bank(&no_title).unwrap().title, "Transação do banco");
    }

    #[test]
    fn le_datas_iso() {
        assert_eq!(parse_date_ms("1970-01-01T00:00:01Z"), Some(1000));
        assert_eq!(parse_date_ms("2026-11-20"), Some(1_795_132_800_000));
        assert_eq!(parse_date_ms("ontem"), None);
        let now = OffsetDateTime::from_unix_timestamp(1_795_132_800).unwrap();
        assert_eq!(date_from(now), "2025-11-20");
    }

    #[test]
    fn nome_do_banco_vem_das_contas() {
        // Nomes reais vindos do MeuPluggy.
        let account = |kind: &str, name: Option<&str>| Account {
            id: "a".into(),
            kind: kind.into(),
            name: name.map(String::from),
            number: None,
            balance: None,
            credit_data: None,
            bank_data: None,
        };
        let name = |accounts: &[Account]| institution_name(accounts);
        assert_eq!(
            name(&[account("BANK", Some("Mercado Pago")), account("CREDIT", Some("Mercado Pago"))]),
            Some("Mercado Pago".into())
        );
        assert_eq!(
            name(&[account("BANK", Some("CAIXA")), account("CREDIT", Some("CAIXA ELO GRAFITE INTERNACIONA"))]),
            Some("CAIXA".into())
        );
        assert_eq!(
            name(&[
                account("BANK", Some("Nu Pagamentos S.A. - Instituição de Pagamento")),
                account("CREDIT", Some("gold"))
            ]),
            Some("Nu Pagamentos S.A.".into())
        );
        assert_eq!(
            name(&[account("BANK", Some("itau")), account("CREDIT", Some("Itau Uniclass Mult Visa Signature"))]),
            Some("Itau".into())
        );
        // Só cartão: usa o nome dele.
        assert_eq!(name(&[account("CREDIT", Some("gold"))]), Some("Gold".into()));
        assert_eq!(name(&[account("BANK", Some(" ")), account("BANK", None)]), None);
    }

    #[test]
    fn id_do_registro_e_estavel_e_separado_por_usuario() {
        let ana = Uuid::from_u128(1);
        let bia = Uuid::from_u128(2);
        assert_eq!(record_id(ana, "tx"), record_id(ana, "tx"));
        assert_ne!(record_id(ana, "tx"), record_id(bia, "tx"));
        assert_ne!(record_id(ana, "tx"), record_id(ana, "tx2"));
    }

    fn sign(secret: &str, t: i64, body: &[u8]) -> String {
        let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(format!("{t}.").as_bytes());
        mac.update(body);
        format!("t={t},v1={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn confere_assinatura_do_webhook() {
        let body = br#"{"event":"item/updated","itemId":"x"}"#;
        let header = sign("whsec_abc", 1000, body);
        assert!(verify_signature("whsec_abc", Some(&header), body, 1100));
        assert!(!verify_signature("whsec_outro", Some(&header), body, 1100));
        assert!(!verify_signature("whsec_abc", Some(&header), b"{}", 1100));
        assert!(!verify_signature("whsec_abc", Some(&header), body, 1000 + 301));
        assert!(!verify_signature("whsec_abc", None, body, 1000));
        assert!(!verify_signature("whsec_abc", Some("t=1000,v1=zz"), body, 1000));
    }

    #[test]
    fn monta_faturas_mensais_com_projecao_de_parcelas() {
        let bills = vec![
            Bill {
                id: "b1".into(),
                due_date: Some("2026-11-12T00:00:00.000Z".into()),
                bill_closing_date: Some("2026-11-05T00:00:00.000Z".into()),
                total_amount: Some(1000.0),
                payments: vec![crate::pluggy::BillPayment { amount: Some(1000.0) }],
            },
            Bill {
                id: "b2".into(),
                due_date: Some("2026-12-12T00:00:00.000Z".into()),
                bill_closing_date: Some("2026-12-04T00:00:00.000Z".into()),
                total_amount: Some(500.0),
                payments: vec![],
            },
        ];
        let txs = vec![
            // Antes do fechamento: já está na fatura de dezembro.
            Transaction {
                id: "t1".into(),
                date: "2026-12-02T12:00:00.000Z".into(),
                description: Some("SUPERMERCADO".into()),
                amount: 100.0,
                kind: "DEBIT".into(),
                status: Some("POSTED".into()),
                category: None,
                category_id: None,
                credit_card_metadata: None,
            },
            // Pós-fechamento: cai na fatura aberta de janeiro/2027.
            Transaction {
                id: "t2".into(),
                date: "2026-12-10T12:00:00.000Z".into(),
                description: Some("FARMACIA".into()),
                amount: 80.5,
                kind: "DEBIT".into(),
                status: Some("POSTED".into()),
                category: None,
                category_id: None,
                credit_card_metadata: None,
            },
            // Pagamento negativo: ignorado.
            Transaction {
                id: "t3".into(),
                date: "2026-12-11T12:00:00.000Z".into(),
                description: Some("PAGAMENTO DE FATURA".into()),
                amount: -500.0,
                kind: "CREDIT".into(),
                status: Some("POSTED".into()),
                category: None,
                category_id: None,
                credit_card_metadata: None,
            },
            // Parcela futura em fevereiro/2027.
            Transaction {
                id: "t4".into(),
                date: "2027-02-02T12:00:00.000Z".into(),
                description: Some("PARCELA 2/3".into()),
                amount: 250.0,
                kind: "DEBIT".into(),
                status: Some("PENDING".into()),
                category: None,
                category_id: None,
                credit_card_metadata: None,
            },
        ];

        let out = build_card_monthly_bills(&bills, &txs);
        assert_eq!(out.len(), 4);
        assert_eq!((out[0].month.as_str(), out[0].amount_cents, out[0].status.as_str()), ("2026-11", 100_000, "paid"));
        assert!(out[0].categories.is_empty());
        assert_eq!((out[1].month.as_str(), out[1].amount_cents, out[1].status.as_str()), ("2026-12", 50_000, "closed"));
        assert_eq!(
            out[1].categories,
            vec![BillCategoryTotal { category: "food".into(), amount_cents: 10_000 }]
        );
        assert_eq!((out[2].month.as_str(), out[2].amount_cents, out[2].status.as_str()), ("2027-01", 8_050, "open"));
        assert_eq!(
            out[2].categories,
            vec![BillCategoryTotal { category: "health".into(), amount_cents: 8_050 }]
        );
        assert_eq!(
            (out[3].month.as_str(), out[3].amount_cents, out[3].status.as_str()),
            ("2027-02", 25_000, "projected")
        );
        assert_eq!(
            out[3].categories,
            vec![BillCategoryTotal { category: "otherExpense".into(), amount_cents: 25_000 }]
        );
    }
}
