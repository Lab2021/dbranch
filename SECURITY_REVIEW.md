# Relatório de Segurança e Arquitetura — dBranch

**Escopo:** revisão do código da branch `claude/postgres-security-review-vmvidr`
(sistema de *branching* de bancos PostgreSQL sobre containers + proxy TCP + Web UI/API).
**Data:** 2026-07-04
**Autor da revisão:** análise de segurança / PostgreSQL

> Este documento lista as fraquezas em ordem de severidade, seguidas de erros
> conceituais e gargalos de performance. Cada item traz o arquivo/linha, a
> explicação e a correção sugerida. Use os checkboxes para acompanhar o ajuste.

---

## Resumo executivo

O dBranch é uma ferramenta de dev muito útil, mas **hoje o modelo de segurança
assume "máquina local, confiável, single-user" e o código não impõe esse
limite em lugar nenhum**. Na prática, qualquer processo na rede (ou qualquer
site que o usuário abrir no navegador) consegue executar SQL arbitrário, ler
dumps completos, apagar projetos e expor os bancos. Os problemas mais graves
são:

1. **API/UI e proxy escutam em `0.0.0.0` sem nenhuma autenticação.**
2. **CORS liberado para qualquer origem** → CSRF/drive-by a partir do navegador.
3. **Containers Postgres publicam a porta em todas as interfaces** com
   **credenciais padrão fracas e fixas**.
4. **Injeção de SQL via nome do banco** no fluxo de import (`reset_database`).
5. **`mount_point` arbitrário sem validação** → escrita/`chown -R`/`rm -rf` como
   o usuário em caminhos fora da área da ferramenta.

Enquanto (1)–(3) não forem resolvidos, tudo o mais é secundário: a superfície
já é totalmente aberta.

---

## 🔴 Críticas (corrigir antes de qualquer uso fora de `localhost` isolado)

### C1 — API HTTP e proxy TCP sem autenticação, ligados em `0.0.0.0`
- [ ] **Arquivos:** `src/web/mod.rs:35` (`SocketAddr::from(([0,0,0,0], port))`),
  `src/main.rs:207` (`format!("0.0.0.0:{}", proxy_port)`).
- **Problema:** o servidor da API (porta 8000) e o proxy Postgres (porta 5432)
  aceitam conexões de **qualquer host da rede**. Não há login, token, nem
  sequer um bind restrito a loopback. Toda a API de administração
  (criar/apagar projeto, rodar SQL, dump/import) fica exposta.
- **Impacto:** RCE de dados — qualquer um na mesma rede/Wi-Fi executa
  `POST /api/projects/:p/branches/:b/query` com `DROP TABLE`, baixa dumps
  completos (`GET .../dump`) ou apaga tudo (`DELETE /api/projects/:p`).
- **Correção:**
  - Bind padrão em `127.0.0.1` (both). Só expor em `0.0.0.0` mediante flag
    explícita (`--host`/`DBRANCH_BIND`) e com aviso.
  - Adicionar autenticação na API (token no header, gerado no `start` e
    exibido no terminal — modelo do Jupyter). Middleware que rejeita
    requisições sem o token.
  - Para o proxy, no mínimo documentar que ele herda a autenticação do
    Postgres — mas a porta ainda não deveria estar em `0.0.0.0` por padrão.

### C2 — CORS `Any/Any/Any` + ausência de auth = CSRF total
- [ ] **Arquivo:** `src/web/mod.rs:24-29`
  (`CorsLayer::new().allow_methods(Any).allow_origin(Any).allow_headers(Any)`).
- **Problema:** com CORS liberado e sem cookies/token, **qualquer página web
  que o usuário abrir** pode disparar `fetch("http://127.0.0.1:8000/api/...")`
  e administrar o dBranch do usuário (rodar SQL, dumpar dados, apagar
  projetos). Mesmo com o bind em loopback (C1), o navegador do próprio usuário
  vira o vetor.
- **Correção:** remover `allow_origin(Any)`. Restringir a origem à própria UI
  (mesma origem) ou a uma allowlist. Exigir o token de C1 num header custom
  (`X-DBranch-Token`) — headers custom forçam *preflight* e bloqueiam o CSRF
  simples de formulário.

### C3 — Portas dos containers publicadas em todas as interfaces
- [ ] **Arquivo:** `src/runtime.rs:154-155`
  (`-p {host_port}:{container_port}` sem IP → Docker faz bind em `0.0.0.0`).
- **Problema:** cada branch publica o Postgres em `0.0.0.0:<porta>`. Somado às
  credenciais padrão (C4), qualquer host da rede conecta direto no banco,
  driblando totalmente o proxy/UI.
- **Correção:** publicar como `127.0.0.1:{host_port}:{container_port}`. Se o
  acesso remoto for desejável, torná-lo opt-in explícito.

### C4 — Credenciais padrão fracas, fixas e em texto puro
- [ ] **Arquivo:** `src/config.rs:257-259`
  (`user: "dbranch_user"`, `password: "dbranch_password"`).
- **Problemas combinados:**
  - Senha padrão previsível e igual em toda instalação.
  - Persistida em **texto puro** no JSON de config (`projects/<name>.json`).
  - **Devolvida ao cliente** em várias respostas: `connection_url`/`proxy_url`
    (`src/web/routes.rs:840-843, 870-873, 908-911`) e no endpoint
    `GET /api/defaults` (`src/web/routes.rs:389-397`), que expõe a senha sem
    qualquer autenticação.
- **Correção:**
  - Gerar senha aleatória forte por projeto na criação (ex.: 32 bytes base64).
  - Não retornar a senha em endpoints não autenticados; idealmente nunca em
    JSON — devolver a URL só sob demanda autenticada.
  - Restringir permissões do arquivo de config no disco (`0600`).

### C5 — Injeção de SQL via nome do banco no `reset_database`
- [ ] **Arquivo:** `src/dump.rs:344-347`
  (`format!("DROP DATABASE IF EXISTS \"{}\";", db)` e o `CREATE` correspondente).
- **Problema:** `db` vem de `postgres_database`, definido livremente pelo
  usuário via API (`CreateProjectBody`/`UpdateProjectBody`) **sem validação**.
  Um valor como `x"; DROP DATABASE "postgres` (ou usando o `;` interno) é
  interpolado direto no SQL e executado no `import` com `ImportMode::Reset`.
  Como roda em `psql -c`, `ON_ERROR_STOP` não está presente aqui e múltiplos
  comandos passam.
- **Impacto:** SQL arbitrário no cluster (drop de outros bancos, etc.).
- **Correção:** validar o nome do banco com a mesma regra de `validate_name`
  (charset restrito) **na entrada da API**, e/ou usar aspas duplas com escape
  correto (`db.replace('"', "\"\"")`). Adicionar `-v ON_ERROR_STOP=1` no
  `reset_database`.

### C6 — `mount_point` arbitrário sem validação → escrita/chown/rm fora da área
- [ ] **Arquivos:** `src/web/routes.rs:228-243` (create) e `301-331` (update);
  uso em `src/database_operator.rs:50-57` (cria dirs), `647-699`
  (`normalize_ownership` faz `chown -R` como **root** dentro do container sobre
  um bind mount do host), e `src/web/routes.rs:579-583` / `679-682`
  (`remove_dir_all` no delete).
- **Problema:** `mount_point` é aceito como string livre. O nome do projeto é
  validado, mas o caminho base não. Consequências:
  - `create_dir_all`/escrita de dados em qualquer caminho gravável pelo usuário.
  - `normalize_ownership` roda `alpine chown -R uid:gid /data` como root sobre
    `mount_point/<proj>/<branch>/data` — recursivo, sobre um caminho
    influenciável.
  - `delete_project` faz `remove_dir_all(mount_point/<proj>)` — apaga
    recursivamente um caminho derivado de entrada não validada.
- **Correção:** validar/normalizar `mount_point` (canonicalizar, exigir que
  esteja dentro de uma raiz permitida / diretório do usuário; recusar `..`,
  symlinks e caminhos de sistema). Nunca rodar `chown -R` sobre caminho não
  confiável.

---

## 🟠 Altas

### A1 — Upload de import sem limite de tamanho (DoS / disco cheio)
- [ ] **Arquivo:** `src/web/routes.rs:52-60`
  (`.layer(DefaultBodyLimit::disable())`).
- **Problema:** o comentário diz que "ainda limitamos o timeout por statement
  no consumidor", mas **isso não existe** no caminho de import — `import_branch`
  faz `copy` do stream inteiro sem limite de bytes nem timeout. Um cliente não
  autenticado pode encher o disco / travar o host.
- **Correção:** impor um teto configurável de tamanho (streaming com contador),
  timeout global do import, e exigir autenticação (C1).

### A2 — `classify()`/`validate_single_statement()` tratados como controle de segurança
- [ ] **Arquivo:** `src/query.rs:63-102`, docstring `:8-13`.
- **Problema:** o "single statement only" é apresentado como proteção
  ("protects against accidental DROP TABLE ..."), mas é facilmente burlável e
  **não é um limite de segurança**:
  - A checagem de `;` não entende strings/`dollar-quoting`/comentários; e
    mesmo um único statement faz estrago (`DROP TABLE`, `COPY ... TO PROGRAM`
    → execução de comando no container!).
  - `classify()` por primeira palavra é heurístico: `WITH x AS (... DELETE ...)`
    é classificado como `Read` e recebe `LIMIT`, mas ainda executa.
- **Impacto:** `COPY ... TO PROGRAM 'sh -c ...'` dá **execução de comando**
  dentro do container Postgres (rodando como o usuário do host, na rede
  `dbranch-network`). Sem auth (C1), isso é crítico.
- **Correção:** deixar claro que o endpoint de query é *administrativo* e exige
  autenticação; não vendê-lo como sandbox. Se quiser sandbox real, rode como
  role Postgres sem `pg_execute_server_program`/superuser e sem `COPY PROGRAM`.

### A3 — `branch`/`source` usados sem validação de charset em vários handlers
- [ ] **Arquivos:** `src/web/routes.rs` — `dump_branch` (`:698`) e
  `import_branch` (`:744`) **não** verificam se o branch existe/é válido antes
  de montar `container_name` e chamar `exec`; `create_branch` valida `body.name`
  mas **não** valida `body.source` (`:608`), embora o compare com branches
  existentes.
- **Problema:** embora os argumentos sejam passados como *array* (sem shell,
  então **não** há command injection), a ausência de `validate_name` no branch
  significa que caracteres inesperados chegam a nomes de container/paths. Em
  `create_branch`, `body.name` validado + `source` só aceito se existir mitiga,
  mas a inconsistência é uma pegadinha para regressões futuras.
- **Correção:** aplicar `validate_name` de forma consistente em **todo**
  parâmetro `project`/`branch`/`source`/`against` que chega pela API/CLI, antes
  de usá-lo em path ou nome de container. Centralizar num extractor/guard.

### A4 — Mensagens de erro internas vazadas ao cliente
- [ ] **Arquivo:** `src/web/routes.rs:936-953` (`IntoResponse for ApiError`)
  — o `_ => (INTERNAL_SERVER_ERROR, self.0.to_string())` devolve a mensagem
  crua, que inclui caminhos de disco, stderr do Docker/psql, etc.
- **Problema:** *information disclosure* — expõe layout do host, nomes de
  container, trechos de SQL e detalhes do runtime a um cliente não autenticado.
- **Correção:** logar o detalhe no servidor e devolver mensagem genérica para
  5xx. Manter mensagens específicas só para erros "de usuário" (4xx).

### A5 — `delete_project` / `delete_branch` ignoram falhas silenciosamente
- [ ] **Arquivos:** `src/web/routes.rs:573-589` e `659-687`
  (`let _ = op.delete_database(...)`, `let _ = std::fs::remove_dir_all(...)`,
  `let _ = std::fs::remove_file(...)`).
- **Problema:** o registro é removido mesmo se o container não foi parado ou os
  dados não foram apagados. Resultado: containers órfãos ainda **escutando na
  rede** com os dados, e dados residuais no disco — divergência entre estado
  reportado e realidade (também um risco de segurança: banco "apagado" continua
  acessível).
- **Correção:** propagar erros (ou ao menos retornar 207/aviso com a lista de
  falhas, como já é feito em `resume_project`). Confirmar container parado
  antes de remover o registro.

---

## 🟡 Médias

### M1 — Timeout de query não mata o processo `psql`
- [ ] **Arquivo:** `src/query.rs:181-203`. O handle foi movido para
  `wait_with_output()`, então no timeout **não há `.kill()`**; o comentário
  admite isso e conta com o *drop* para "ceifar" o filho. Um `docker exec psql`
  pendurado pode continuar rodando a query pesada no servidor.
- **Correção:** não mover o handle; usar `child.start_kill()`/`kill()` ao
  expirar o timeout, e/ou aplicar `statement_timeout` no próprio Postgres.

### M2 — Config e registry sem escrita atômica
- [ ] **Arquivos:** `src/config.rs:521-534` (`save_to`) e `590-606` (registry
  `save`) usam `File::create` + `BufWriter` direto no arquivo final.
- **Problema:** uma falha no meio da escrita (crash, disco cheio) corrompe o
  JSON; como vários fluxos leem/gravam concorrentemente (loop `sync_config` a
  cada 2s + handlers HTTP), há janela de corrupção/leitura parcial.
- **Correção:** escrever em arquivo temporário no mesmo diretório e `rename`
  atômico. Considerar lock de arquivo para serializar escritas.

### M3 — Nome de extensão validado, mas o resto do fluxo SQL não segue o padrão
- [ ] **Arquivo:** `src/database_operator.rs:530-536` — bom: valida o charset
  do nome da extensão antes de interpolar. Porém o mesmo cuidado **não** é
  aplicado ao nome do banco (C5) nem consistentemente aos nomes de branch (A3).
- **Correção:** extrair a validação para uma função única e aplicá-la a todo
  identificador que vá para SQL/shell/paths.

### M4 — Race conditions na alocação de porta e criação de branch
- [ ] **Arquivos:** `src/config.rs:756-801` (`get_valid_port_excluding` faz
  `TcpListener::bind` para testar e **libera** — TOCTOU) e o fluxo
  `create_branch` (checa-aloca-salva sem lock).
- **Problema:** duas criações concorrentes podem escolher a mesma porta ou
  colidir nomes; o `bind` de teste não reserva a porta.
- **Correção:** serializar criação de branch/projeto (mutex por registry) ou
  tratar o erro de "porta em uso" na subida do container e re-tentar.

### M5 — Segredos em logs / URLs
- [ ] A senha aparece em `connection_url`/`proxy_url` retornadas e em `dbranch
  url` (`src/cli.rs:544-547`). URLs com senha tendem a vazar em históricos,
  logs de proxy e prints. Ver também C4.
- **Correção:** oferecer a URL sem a senha por padrão, com flag explícita para
  incluí-la.

---

## 🧠 Erros conceituais

### K1 — Modelo de confiança indefinido
O código mistura "ferramenta local single-user" (assume que quem fala com a API
é dono da máquina) com bind em `0.0.0.0` e CORS aberto (assume rede). **Escolha
um modelo e imponha-o.** Recomendação: local-first (loopback + token), com
exposição de rede como opção consciente.

### K2 — `synchronous_commit=off` + `autovacuum=off` como padrão
- **Arquivo:** `src/config.rs:280-286`. Faz sentido para branches efêmeras, mas:
  - `synchronous_commit=off` **perde transações confirmadas** num crash do host
    — perigoso se alguém usar um branch como algo semi-persistente (o README
    "convida" a isso com import/dump).
  - `autovacuum=off` por tempo indefinido leva a **wraparound de XID** e
    degradação/parada do banco em branches de vida longa. O `VACUUM FREEZE`
    pré-snapshot mitiga na criação, mas não durante o uso.
- **Correção:** documentar em destaque que branches são **descartáveis**; para
  branches longevas, permitir/forçar autovacuum. Não anunciar durabilidade.

### K3 — WAL externo + snapshot: risco de inconsistência de recuperação
- **Arquivos:** `src/database_operator.rs:571-631` (symlink de `pg_wal`) e
  `src/web/routes.rs:632-641` (snapshot separado de data e WAL, **não atômico**).
  O `CHECKPOINT` pré-snapshot ajuda, mas data-dir e WAL são clonados em dois
  passos; se houver escrita entre eles, o branch pode bootar com WAL/dados
  divergentes. O snapshot é feito **com o container possivelmente rodando**
  (só há `is_running` para pular o vacuum), o que equivale a um backup a quente
  sem `pg_start_backup`.
- **Correção:** parar (ou `CHECKPOINT` + `pg_backup_start/stop`, ou fsync +
  freeze) o container de origem durante o clone; clonar data+WAL numa unidade
  consistente. No mínimo, documentar o requisito de container parado para
  branch 100% consistente.

### K4 — Heurística Read/Write não deve decidir semântica
- Ver A2. Classificar por primeira palavra e envelopar em `SELECT * FROM (...)`
  quebra em `EXPLAIN (FORMAT JSON)`, comandos com múltiplos CTEs mutáveis, e dá
  falsa sensação de "read-only".

### K5 — `sync_config` por polling a cada 2s
- **Arquivo:** `src/main.rs:142-192`. Reler e reserializar a config inteira a
  cada 2s por projeto é frágil (corrida com escritas — ver M2) e não escala com
  muitos projetos. Um canal/notify ou recarga sob demanda seria mais correto.

---

## 🐢 Gargalos de performance

### P1 — `docker exec` por operação (custo de processo por query)
- **Arquivos:** `query.rs`, `schema.rs`, `dump.rs`, `database_operator.rs`.
  Toda query/introspecção sobe um processo `docker exec ... psql`. O overhead
  de *spawn* domina em cargas interativas; introspecção roda 3 execs por branch.
- **Sugestão:** manter um pool de conexões real (driver `tokio-postgres`) em vez
  de shell-out; já elimina spawns e resolve boa parte da injeção por interpolação.

### P2 — `status_overview`/`list_projects` são O(projetos × branches) sequenciais
- **Arquivo:** `src/web/routes.rs:194-217` e `859-889`. Para cada branch faz
  `is_container_running` (um `docker inspect`) e `get_folder_size` (varredura de
  disco) **em série**. Com muitos branches, a página de status fica lenta.
- **Sugestão:** paralelizar com `join_all`; usar um único `docker ps`/`stats`
  para todos os containers em vez de um inspect por branch.

### P3 — `get_valid_port_excluding` recarrega e reparseia todo o registry e
todos os configs a cada alocação de porta
- **Arquivo:** `src/config.rs:756-801`. Além do TOCTOU (M4), relê todos os
  JSONs do disco a cada chamada.
- **Sugestão:** cachear o conjunto de portas em uso; invalidar em mutações.

### P4 — `branch_logs` concatena stdout+stderr inteiros em `String`
- **Arquivo:** `src/web/routes.rs:496-500`. Para containers com log volumoso, o
  `--tail` limita, mas o `String::from_utf8_lossy` sobre buffers grandes ainda
  aloca tudo em memória. Aceitável por causa do `tail`, mas vale um teto.

### P5 — `get_folder_size`/fiemap por branch a cada render de status
- Ver P2. Varredura de árvore de diretórios síncrona no caminho de request
  HTTP. Cachear com TTL curto.

---

## Sugestão de ordem de correção

1. **C1, C2, C3** — fechar a superfície de rede (bind loopback, auth, CORS).
2. **C4, C5, C6** — credenciais fortes, validar `database`/`mount_point`.
3. **A1–A5** — limite de upload, disclaimers do endpoint de query, validação
   consistente, não vazar erros, propagar falhas de delete.
4. **M1–M5** — timeout que mata o processo, escrita atômica, races.
5. **K1–K5 / P1–P5** — decisões de arquitetura e performance (migrar para
   driver Postgres com pool resolve P1 e boa parte de C5/A2 de uma vez).

---

*Observação:* a superfície de "command injection via shell" está, em geral,
**mitigada** porque o código passa argumentos como arrays (`args([...])`) e não
via `sh -c`. Os vetores reais de execução são o SQL (`COPY ... TO PROGRAM`, C5)
e o `chown -R`/`rm -rf` sobre caminhos não validados (C6), não o shell.
