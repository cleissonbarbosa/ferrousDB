-- Execute este exemplo em um banco novo.
BEGIN;

CREATE TABLE regioes (id INTEGER PRIMARY KEY, nome TEXT NOT NULL);
CREATE TABLE clientes (
    id INTEGER PRIMARY KEY,
    regiao_id INTEGER NOT NULL REFERENCES regioes(id)
);
CREATE TABLE vendas (
    id INTEGER PRIMARY KEY,
    cliente_id INTEGER NOT NULL REFERENCES clientes(id),
    data_venda TEXT NOT NULL,
    status TEXT NOT NULL
);
CREATE TABLE itens_venda (
    id INTEGER PRIMARY KEY,
    venda_id INTEGER NOT NULL REFERENCES vendas(id),
    quantidade INTEGER NOT NULL CHECK (quantidade > 0),
    preco_unitario_centavos INTEGER NOT NULL CHECK (preco_unitario_centavos >= 0),
    desconto_centavos INTEGER CHECK (desconto_centavos >= 0)
);

INSERT INTO regioes VALUES
    (1, 'Nordeste'), (2, 'Sudeste'), (3, 'Norte'), (4, 'Centro-Oeste'), (5, 'Sul');
INSERT INTO clientes VALUES
    (1, 1), (2, 1), (3, 1), (4, 2), (5, 2), (6, 3), (7, 3), (8, 4), (9, 4), (10, 5);
INSERT INTO vendas VALUES
    (101, 1, '2026-10-01', 'concluida'), (102, 1, '2026-10-14', 'enviada'),
    (103, 2, '2026-10-31', 'concluida'), (104, 2, '2026-10-15', 'cancelada'),
    (105, 3, '2026-09-30', 'concluida'), (106, 3, '2026-11-01', 'concluida'),
    (201, 4, '2026-10-11', 'concluida'), (202, 5, '2026-10-22', 'enviada'),
    (301, 6, '2026-10-20', 'concluida'), (302, 7, '2026-10-21', 'concluida'),
    (401, 8, '2026-10-05', 'cancelada'), (501, 10, '2026-10-30', 'concluida');
INSERT INTO itens_venda VALUES
    (1, 101, 2, 1500, 100), (2, 101, 1, 800, NULL), (3, 102, 1, 5000, 500),
    (4, 103, 2, 1200, NULL), (5, 104, 1, 99999, NULL), (6, 105, 1, 99999, NULL),
    (7, 106, 1, 99999, NULL), (8, 201, 3, 3000, NULL), (9, 202, 2, 2000, 1000),
    (10, 302, 1, 1000, NULL), (11, 401, 1, 99999, NULL), (12, 501, 1, 99999, NULL);

CREATE INDEX clientes_por_regiao ON clientes (regiao_id);
CREATE INDEX vendas_por_cliente ON vendas (cliente_id);
CREATE INDEX itens_por_venda ON itens_venda (venda_id);
COMMIT;

-- Relatório de outubro de 2026 para regiões com pelo menos dois clientes.
-- O desconto é por linha. Os valores monetários ficam em centavos inteiros.
SELECT
    r.nome AS regiao,
    COUNT(DISTINCT c.id) AS clientes_cadastrados,
    COUNT(DISTINCT CASE WHEN v.id IS NOT NULL THEN c.id END) AS clientes_com_venda,
    COUNT(DISTINCT v.id) AS pedidos,
    COALESCE(SUM(i.quantidade), 0) AS unidades,
    COALESCE(SUM(i.quantidade * i.preco_unitario_centavos - COALESCE(i.desconto_centavos, 0)), 0)
        AS receita_centavos,
    COALESCE(SUM(CASE WHEN v.status = 'concluida'
        THEN i.quantidade * i.preco_unitario_centavos - COALESCE(i.desconto_centavos, 0)
        ELSE 0 END), 0) AS receita_concluida_centavos
FROM regioes AS r
LEFT JOIN clientes AS c ON c.regiao_id = r.id
LEFT JOIN vendas AS v ON v.cliente_id = c.id
    AND v.data_venda >= '2026-10-01' AND v.data_venda < '2026-11-01'
    AND v.status IN ('concluida', 'enviada')
LEFT JOIN itens_venda AS i ON i.venda_id = v.id
GROUP BY r.id, r.nome
HAVING COUNT(DISTINCT c.id) >= 2
ORDER BY receita_centavos DESC, regiao ASC
LIMIT 5;
