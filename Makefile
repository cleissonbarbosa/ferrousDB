.DEFAULT_GOAL := help

CARGO ?= cargo
DB ?=
DST_ROUNDS ?= 5
VERSION ?=
BENCH_DIR ?= /tmp

.PHONY: help build build-release build-wasm build-ffi build-gui \
	repl gui \
	test test-all test-storage test-dst test-gui test-compat test-fuzz compat-snapshots update-docs \
	fmt fmt-check clippy check audit \
	bump version-check sync-licenses check-licenses release-check \
	bench bench-engine clean

help: ## Mostra esta ajuda com todos os comandos disponíveis
	@echo "FerrousDB — Comandos disponíveis:"
	@echo ""
	@awk 'BEGIN {FS = ":.*## "} \
		/^##@/ { printf "\n\033[1m%s\033[0m\n", substr($$0, 5) } \
		/^[a-zA-Z0-9_-]+:.*## / { printf "  \033[36m%-18s\033[0m %s\n", $$1, $$2 }' $(MAKEFILE_LIST)
	@echo ""
	@echo "Variáveis opcionais: DB=caminho.ferrous  DST_ROUNDS=5  BENCH_DIR=/tmp  VERSION=0.1.0"

##@ Build

build: ## Compila os 7 crates do workspace raiz (debug)
	$(CARGO) build --locked --workspace

build-release: ## Compila o workspace raiz e a GUI em modo release
	$(CARGO) build --locked --release --workspace
	$(CARGO) build --locked --release --manifest-path gui/Cargo.toml

build-wasm: ## Compila ferrous_wasm para o alvo wasm32-unknown-unknown
	$(CARGO) build --locked --target wasm32-unknown-unknown -p ferrous_wasm

build-ffi: ## Compila a biblioteca C-ABI (cdylib/staticlib) em release
	$(CARGO) build --locked --release -p ferrous_ffi

build-gui: ## Compila o cliente desktop (ferrousdb-gui)
	$(CARGO) build --locked --manifest-path gui/Cargo.toml

##@ Execução

repl: ## Abre o shell interativo CLI (use DB=arquivo.ferrous opcionalmente)
	$(CARGO) run --locked --bin ferrousdb -- $(DB)

gui: ## Abre a interface gráfica desktop (use DB=arquivo.ferrous opcionalmente)
	$(CARGO) run --locked --manifest-path gui/Cargo.toml -- $(DB)

##@ Testes

test: ## Executa todos os testes dos 7 crates do workspace raiz
	$(CARGO) test --locked --workspace

test-storage: ## Executa os testes unitários do motor de armazenamento (ferrous_storage)
	$(CARGO) test --locked -p ferrous_storage

test-dst: ## Executa DST (crash, criptografia, MVCC e modelo) com DST_ROUNDS rodadas
	FERROUS_TEST_ROUNDS=$(DST_ROUNDS) $(CARGO) test --locked \
		--test storage_crash --test concurrency --test mvcc_cdc --test model

test-gui: ## Executa os testes unitários da GUI (headless)
	$(CARGO) test --locked --manifest-path gui/Cargo.toml --lib

test-compat: ## Executa a suíte de compatibilidade e fuzzer diferencial vs SQLite 3.54.1
	$(CARGO) test --locked --manifest-path compat/Cargo.toml

test-fuzz: ## Executa os testes dos helpers de fuzzing (stable)
	$(CARGO) test --locked --manifest-path fuzz/Cargo.toml --lib

test-all: test test-gui test-fuzz test-compat ## Executa todas as suítes de testes (workspace + GUI + fuzz + compat)

compat-snapshots: ## Atualiza docs/compat.md com os resultados atuais vs SQLite
	UPDATE_SNAPSHOTS=1 $(CARGO) test --locked --manifest-path compat/Cargo.toml --test cases

update-docs: compat-snapshots sync-licenses ## Regenera docs/compat.md, llms.txt, resumo do README e licenças
	UPDATE_SNAPSHOTS=1 $(CARGO) test --locked --test llms_txt

##@ Qualidade & CI

fmt: ## Formata todo o código-fonte (workspace + GUI + compat + fuzz)
	$(CARGO) fmt --all
	$(CARGO) fmt --manifest-path gui/Cargo.toml
	$(CARGO) fmt --manifest-path compat/Cargo.toml
	$(CARGO) fmt --manifest-path fuzz/Cargo.toml

fmt-check: ## Verifica formatação sem alterar arquivos
	$(CARGO) fmt --all --check
	$(CARGO) fmt --manifest-path gui/Cargo.toml --check
	$(CARGO) fmt --manifest-path compat/Cargo.toml --check
	$(CARGO) fmt --manifest-path fuzz/Cargo.toml --check

clippy: ## Executa Clippy estrito (-D warnings) em todos os alvos do workspace
	$(CARGO) clippy --locked --workspace --all-targets -- -D warnings

check: fmt-check version-check check-licenses clippy build-wasm test-all ## Gate completo pré-PR (fmt + versões + licenças + clippy + wasm + testes)

audit: ## Executa cargo audit nos 4 Cargo.lock do repositório
	$(CARGO) audit
	$(CARGO) audit --file gui/Cargo.lock
	$(CARGO) audit --file compat/Cargo.lock
	$(CARGO) audit --file fuzz/Cargo.lock

##@ Release

bump: ## Define a versão em todos os manifestos e nos 4 Cargo.lock (use VERSION=0.1.0)
	@test -n "$(VERSION)" || { echo "Informe a versão: make bump VERSION=0.1.0"; exit 1; }
	packaging/bump-version.sh "$(VERSION)"

version-check: ## Verifica que manifestos e Cargo.lock estão todos na versão do Cargo.toml
	packaging/bump-version.sh --check

sync-licenses: ## Copia o LICENSE da raiz para todos os crates e pacotes publicáveis
	packaging/check-licenses.sh --sync

check-licenses: ## Verifica que todas as cópias de LICENSE coincidem com o LICENSE da raiz
	packaging/check-licenses.sh

release-check: version-check check-licenses fmt-check clippy ## Valida localmente tudo que precede uma release (sem publicar)
	@ver=$$(awk -F'"' '/^version = "/ { print $$2; exit }' Cargo.toml); \
	tmp=$$(mktemp); trap 'rm -f "$$tmp"' EXIT; \
	packaging/release-info.sh "$$tmp" "v$$ver"
	bash packaging/npm/build.sh
	node packaging/npm/test.mjs
	node packaging/npm/test_ecosystem.mjs
	$(CARGO) build --locked -p ferrous_ffi
	FERROUS_FFI_LIB="$$PWD/target/debug/libferrous_ffi.so" PYTHONPATH=packaging/python \
		python3 -m unittest discover -s packaging/python/tests -v
	bash site/build.sh

##@ Benchmarks & Limpeza

bench: ## Executa benchmark release comparando FerrousDB vs SQLite 3.54.1
	$(CARGO) run --locked --release --manifest-path compat/Cargo.toml -- bench $(BENCH_DIR)

bench-engine: ## Executa o benchmark isolado do motor (examples/bench.rs)
	$(CARGO) run --locked --release --example bench

clean: ## Limpa diretórios target/ de todos os 4 workspaces
	$(CARGO) clean
	$(CARGO) clean --manifest-path gui/Cargo.toml
	$(CARGO) clean --manifest-path compat/Cargo.toml
	$(CARGO) clean --manifest-path fuzz/Cargo.toml
