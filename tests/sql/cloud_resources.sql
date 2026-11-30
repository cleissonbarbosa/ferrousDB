PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS cloud_resources (
    -- Identificação
    id TEXT PRIMARY KEY NOT NULL
        DEFAULT (lower(hex(randomblob(16)))),

    tenant_id TEXT NOT NULL,
    external_id TEXT NOT NULL,
    name TEXT NOT NULL,
    description TEXT,

    -- Classificação
    provider TEXT NOT NULL
        CHECK (provider IN ('AWS', 'AZURE', 'GCP', 'OCI')),

    resource_type TEXT NOT NULL,
    region TEXT NOT NULL,
    account_id TEXT NOT NULL,

    environment TEXT NOT NULL DEFAULT 'development'
        CHECK (environment IN (
            'development', 'staging', 'production'
        )),

    -- Estado
    status TEXT NOT NULL DEFAULT 'active'
        CHECK (status IN (
            'active', 'inactive', 'pending', 'deleted'
        )),

    is_public INTEGER NOT NULL DEFAULT 0
        CHECK (is_public IN (0, 1)),

    is_encrypted INTEGER NOT NULL DEFAULT 0
        CHECK (is_encrypted IN (0, 1)),

    -- Segurança
    risk_score INTEGER NOT NULL DEFAULT 0
        CHECK (risk_score BETWEEN 0 AND 100),

    risk_level TEXT GENERATED ALWAYS AS (
        CASE
            WHEN risk_score >= 90 THEN 'critical'
            WHEN risk_score >= 70 THEN 'high'
            WHEN risk_score >= 40 THEN 'medium'
            ELSE 'low'
        END
    ) STORED,

    -- Rede
    private_ip TEXT,
    public_ip TEXT,
    network_cidr TEXT,
    mac_address TEXT,

    -- Custos em centavos
    monthly_cost_cents INTEGER NOT NULL DEFAULT 0
        CHECK (monthly_cost_cents >= 0),

    currency TEXT NOT NULL DEFAULT 'USD'
        CHECK (length(currency) = 3),

    -- Documentos JSON
    tags TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(tags) AND json_type(tags) = 'object'),

    metadata TEXT NOT NULL DEFAULT '{}'
        CHECK (json_valid(metadata) AND json_type(metadata) = 'object'),

    configuration TEXT NOT NULL DEFAULT '{}'
        CHECK (
            json_valid(configuration)
            AND json_type(configuration) = 'object'
        ),

    permissions TEXT NOT NULL DEFAULT '[]'
        CHECK (
            json_valid(permissions)
            AND json_type(permissions) = 'array'
        ),

    security_groups TEXT NOT NULL DEFAULT '[]'
        CHECK (
            json_valid(security_groups)
            AND json_type(security_groups) = 'array'
        ),

    -- Coluna virtual extraída de um JSON
    owner TEXT GENERATED ALWAYS AS (
        json_extract(tags, '$.owner')
    ) VIRTUAL,

    -- Auditoria
    created_by TEXT,
    updated_by TEXT,

    version INTEGER NOT NULL DEFAULT 1
        CHECK (version > 0),

    checksum BLOB,

    -- Controle temporal
    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
    last_scan_at TEXT,
    deleted_at TEXT,

    -- Relacionamento hierárquico
    parent_resource_id TEXT,

    CONSTRAINT fk_parent_resource
        FOREIGN KEY (parent_resource_id)
        REFERENCES cloud_resources(id)
        ON DELETE SET NULL
        ON UPDATE CASCADE,

    CONSTRAINT uq_cloud_resource
        UNIQUE (tenant_id, provider, account_id, external_id),

    CONSTRAINT chk_deletion_status
        CHECK (
            (status = 'deleted' AND deleted_at IS NOT NULL)
            OR
            (status <> 'deleted' AND deleted_at IS NULL)
        ),

    CONSTRAINT chk_updated_at
        CHECK (updated_at >= created_at),

    CONSTRAINT chk_self_reference
        CHECK (parent_resource_id <> id),

    CONSTRAINT chk_name
        CHECK (length(trim(name)) BETWEEN 1 AND 150)

) STRICT;

-- Índice composto
CREATE INDEX IF NOT EXISTS idx_resources_tenant_provider
    ON cloud_resources (tenant_id, provider, region);

-- Índice parcial
CREATE INDEX IF NOT EXISTS idx_resources_critical
    ON cloud_resources (tenant_id, risk_score DESC)
    WHERE risk_score >= 90 AND deleted_at IS NULL;

-- Índice baseado em expressão
CREATE INDEX IF NOT EXISTS idx_resources_name_lower
    ON cloud_resources (lower(name));

-- Índice sobre propriedade JSON
CREATE INDEX IF NOT EXISTS idx_resources_metadata_type
    ON cloud_resources (json_extract(metadata, '$.type'));

-- Índice sobre coluna gerada
CREATE INDEX IF NOT EXISTS idx_resources_owner
    ON cloud_resources (owner);

-- Índice temporal
CREATE INDEX IF NOT EXISTS idx_resources_created_at
    ON cloud_resources (created_at DESC);

-- Trigger para atualização automática de auditoria
CREATE TRIGGER IF NOT EXISTS trg_resources_update
AFTER UPDATE ON cloud_resources
FOR EACH ROW
WHEN NEW.version = OLD.version
BEGIN
    UPDATE cloud_resources
    SET
        updated_at = CURRENT_TIMESTAMP,
        version = OLD.version + 1
    WHERE id = NEW.id;
END;
