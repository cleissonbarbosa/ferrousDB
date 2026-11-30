# FerrousDB × SQLite

Medições de 30 de novembro de 2026. FerrousDB `0.1.0-rc.1` no commit `c0d973e` e SQLite `3.51.0`, em Linux x86-64 com Ryzen 5 5600G, Rust `1.100.0` em modo release e SSD NVMe SanDisk com ext4.

## Resultados

Mediana em milissegundos por operação. Os cenários abaixo usam 100 mil linhas, exceto a carga de 10 mil linhas em uma tabela vazia.

| Operação | FerrousDB em memória | SQLite em memória | FerrousDB em arquivo | SQLite em arquivo |
| --- | ---: | ---: | ---: | ---: |
| Buscar uma linha por ID indexado | 0,023 | 0,007 | 0,031 | 0,025 |
| Buscar uma linha por texto sem índice | 4,14 | 3,48 | 4,03 | 3,40 |
| `GROUP BY` com `COUNT` e `SUM` | **7,90** | 17,42 | **8,34** | 17,02 |
| `ORDER BY amount, id LIMIT 50` | 45,81 | **4,62** | 51,35 | **4,66** |
| Atualizar uma linha em autocommit | 0,085 | 0,050 | 9,46 | **2,31** |
| Atualizar 100 linhas em uma transação | 21,94 | 0,57 | 36,15 | **8,98** |
| Reabrir e buscar a primeira linha por índice | — | — | 28,19 | **0,166** |
| Inserir 10 mil linhas em uma transação | 32,74 | 4,55 | 43,76 | **9,28** |

- **Consultas.** O FerrousDB levou cerca de metade do tempo no agrupamento em dez categorias. Na ordenação com limite, levou 11× o tempo do SQLite em arquivo. O FerrousDB ordena todas as linhas elegíveis antes de aplicar o limite. [Implementação de `ORDER BY`](../../src/core/query.rs#L1279)
- **Escritas.** O autocommit do FerrousDB passou de 1,27 ms em 1.000 linhas para 9,46 ms em 100 mil. O SQLite passou de 2,11 ms para 2,31 ms. O FerrousDB serializa e substitui o arquivo completo a cada commit. No modo medido, o SQLite grava as páginas alteradas. [Persistência do FerrousDB](../../src/core/db.rs#L787) · [Commit atômico do SQLite](https://www.sqlite.org/atomiccommit.html)
- **Abertura e espaço.** Com 100 mil linhas, os arquivos principais tinham 2,27 MiB no FerrousDB e 3,95 MiB no SQLite. O FerrousDB guarda a definição do índice e reconstrói suas entradas na abertura. Seu log SQL após a carga ocupava mais 3,26 MiB, elevando o total a 5,53 MiB. [Formato do FerrousDB](../../src/core/file.rs)

O [registro em JSON](../../.ecc/benchmarks/ferrousdb-sqlite.json) inclui todos os cenários de 1.000, 10.000 e 100.000 linhas, com p50, p95, mediana de cada rodada e tamanhos em bytes.

## Método

- Um processo fixado à CPU lógica 5, com uma conexão por banco. O programa alterna a ordem dos bancos a cada amostra e verifica os resultados das consultas e as contagens de linhas alteradas.
- Mesma tabela de quatro colunas, mesmos dados, mesmo índice explícito em `id` e mesmo SQL. As duas bibliotecas preparam cada instrução durante a medição e materializam as linhas retornadas. As leituras usam a API `query` do FerrousDB, que não grava no log SQL. As escritas usam `execute`, que registra as instruções quando o banco está em arquivo.
- O SQLite em arquivo usou `journal_mode=DELETE`, `synchronous=EXTRA` e cache de até 16 MiB por conexão durante as operações sobre a base aberta. O teste de reabertura usa o cache do sistema operacional já aquecido e mede desde a abertura até a primeira consulta por índice. [PRAGMAs do SQLite](https://www.sqlite.org/pragma.html#pragma_synchronous)
- Duas rodadas. Por rodada, foram descartados 5 aquecimentos antes de 31 amostras de cada leitura, 3 antes de 21 amostras de cada atualização ou reabertura e 2 antes de 11 amostras de carga. O p50 é a mediana das duas rodadas combinadas. O p95 usa o valor na posição `ceil(0,95 × n)` das amostras ordenadas.
- Cada atualização em lote executa 100 instruções `UPDATE` entre `BEGIN` e `COMMIT`. A carga executa 100 instruções `INSERT` com 100 valores cada, em uma transação. A criação da tabela e do índice fica fora da medição. O teste cobre execução sequencial com cache aquecido.

## Reproduzir

Na raiz do repositório, com Rust e a biblioteca compartilhada do SQLite disponível para linkedição (`libsqlite3-dev` no Debian e Ubuntu).

```sh
sh benchmarks/sqlite/run.sh "$PWD" > benchmark-sqlite.csv
```

Passe um diretório existente do sistema de arquivos que deseja medir. O script cria uma subpasta temporária para as bases e a remove ao sair. Para usar uma biblioteca específica, defina `SQLITE_LIB_DIR`. Neste teste, a biblioteca veio do ambiente Conda.

```sh
RUSTUP_TOOLCHAIN=1.100.0 SQLITE_LIB_DIR="$CONDA_PREFIX/lib" \
  taskset -c 5 sh benchmarks/sqlite/run.sh "$PWD" > benchmark-sqlite.csv
```

O CSV guarda tempos individuais em nanossegundos. As linhas iniciadas por `#` registram a versão do SQLite efetivamente vinculada e os tamanhos, em bytes, após a carga inicial. Cada linha `file_bytes` contém a quantidade de registros, os tamanhos dos arquivos principais do FerrousDB e do SQLite e o tamanho do log do FerrousDB.
