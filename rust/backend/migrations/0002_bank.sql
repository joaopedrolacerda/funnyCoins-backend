-- Bancos conectados pela Pluggy (Open Finance). item_id é o id do item na Pluggy.
CREATE TABLE bank_items (
    item_id TEXT PRIMARY KEY,
    user_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    connector_name TEXT NOT NULL,
    status TEXT NOT NULL,
    last_synced_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now()
);

CREATE INDEX bank_items_user_id ON bank_items (user_id);

-- Transações já importadas. imported guarda o data como foi gravado, para saber se o usuário mexeu no registro.
-- Fica mesmo depois de desconectar o banco, para não duplicar se ele for conectado de novo com os mesmos ids.
CREATE TABLE bank_transactions (
    user_id UUID NOT NULL REFERENCES users (id) ON DELETE CASCADE,
    external_id TEXT NOT NULL,
    item_id TEXT NOT NULL,
    record_id UUID NOT NULL,
    imported JSONB NOT NULL,
    PRIMARY KEY (user_id, external_id)
);
