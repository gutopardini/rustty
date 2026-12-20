# Spec: Restauração de Abas e Sessão (Estilo Chrome) — Rustty

> Especificação técnica e de produto para o item do roadmap no [README.md](../README.md):
> *"Chrome-style tab & session restore: reopen recently closed tabs and automatically restore open windows, tabs, custom labels, and working directories after an abrupt close or crash."*

---

## 1. Objetivo e Motivação

O Rustty é usado durante o dia inteiro com múltiplas abas dedicadas a shells e CLIs de LLMs (Claude, Codex, Antigravity, Cursor, Kiro, Grok). Fechar uma aba por acidente (`Ctrl+Shift+W`, clique no `×` ou `Ctrl+D`) ou perder o processo por crash, queda do compositor Wayland ou reinício do sistema quebra o contexto de trabalho (diretórios ativos, organização das abas e nomes customizados).

Inspirado na experiência do **Google Chrome**, esta feature introduz quatro pilares integrados, respeitando a filosofia do Rustty de **zero bloat em dependências** e **zero I/O no hot path de renderização/PTY**:

1. **Reabrir aba fechada (Undo Close Tab)** — pilha LIFO com restauração na posição original.
2. **Restauração de sessão na inicialização** — modo configurável (*Somente após crash*, *Continuar de onde parou* ou *Desativado*).
3. **Recuperação após encerramento abrupto (Crash Restore)** — detecção confiável de crash + banner não-bloqueante estilo Chrome.
4. **Botão direito no `+` e menu de contexto na barra de abas** — acesso rápido a *Recuperar última aba* e lista *Fechadas recentemente*.

---

## 2. Escopo e Não-Objetivos

### No escopo (Fase 1 — MVP)
- Pilha LIFO de abas fechadas recentemente (em memória + persistida em disco, até 25 itens).
- Atalho de teclado (`Alt+Shift+T` no Linux, `⌘Shift+T` / `Alt+Shift+T` no macOS) para recuperar a última aba fechada.
- Persistência atômica da sessão atual (ordem das abas, aba ativa, `cwd`, `label` customizado, último `title`, `agent` ativo + `session_id` e geometria lógica da janela).
- Retomada automática segura de CLIs de IA ativos na aba ao restaurar sessão ou reabrir aba fechada (`claude --resume <id>`, `codex resume <id>`, `agy --resume <id>`, entre outros — nunca reexecutando comandos arbitrários do shell).
- Captura de `cwd` via `/proc/<pid>/cwd` (Linux) / `process_cwd` (macOS) no worker `rustty-poll` existente + suporte a **OSC 7** em [src/term.rs](../src/term.rs).
- Detecção de encerramento limpo vs. crash com isolamento entre múltiplas instâncias simultâneas do Rustty.
- Banner flutuante não-bloqueante de recuperação pós-crash (renderizado em GPU / Glass).
- Menu de contexto ao clicar com o **botão direito no `+`** (ou na barra de abas) com *Recuperar última aba* e *Fechadas recentemente*.
- Configuração `restore=crash|always|off` em `ui.conf` e no painel **Appearance** ([src/settings.rs](../src/settings.rs)).
- Escape hatch via CLI / env (`--no-restore` ou `RUSTTY_NO_RESTORE=1`).

### Fora do escopo inicial (Fase 2 — Evoluções futuras)
- **Preview de scrollback anterior** (últimas ~200 linhas esmaecidas acima de um separador `─── Session restored ───`).
- **Grupos de abas / abas fixadas (pinned tabs)**.
- **Dropdown global de busca de abas** (ícone `⌄` estilo Chrome Tab Search).

> **Regra de segurança:** O Rustty **nunca** reexecuta comandos arbitrários do shell (risco de reexecutar `rm`, `git push`, migrations ou deploys). Apenas CLIs de IA conhecidos que estavam ativos em primeiro plano na aba são retomados automaticamente com IDs de sessão validados (`[a-zA-Z0-9_-]`); abas em shell comum reabrem apenas o shell limpo no `cwd` salvo.

---

## 3. Experiência do Usuário (UX)

### 3.1 Recuperar aba fechada (Chrome-style Undo Close)
- Sempre que uma aba é fechada — seja por atalho (`Ctrl+Shift+W` / `Ctrl+Shift+Q` / `⌘W`), clique no `×` ou encerramento do shell (`exit` / `Ctrl+D` via `Wake::Closed`) — um registro `ClosedTab` é empilhado no topo da pilha LIFO:
  - `original_index`: posição que a aba ocupava na barra.
  - `cwd`: último diretório conhecido do shell.
  - `label`: nome customizado (`Tab.label`), se existir.
  - `title`: último título OSC do shell (para exibição no menu *Fechadas recentemente* e legenda inicial).
  - `agent`: último `Agent` detectado na aba (para ícone no menu *Fechadas recentemente*).
  - `closed_at`: timestamp Unix em segundos.
- **Ao acionar Recuperar:**
  1. Remove o item do topo da pilha (`pop`).
  2. Resolve o `cwd`: se o diretório ainda existir (`is_dir()`), usa-o; caso tenha sido removido/desmontado, faz fallback para `ui.cwd` → `$HOME` → diretório atual.
  3. Insere a nova aba na posição `original_index.min(tabs.len())` (mesma posição que tinha antes, como no Chrome).
  4. Reaplica `tab.label` (se havia) e inicializa `tab.title` com o título anterior até o novo shell emitir seu título.
  5. Foca imediatamente a aba restaurada.
  6. Funciona mesmo quando há **apenas 1 aba aberta** (quando a barra de abas está oculta); reabrir traz a 2ª aba e exibe a barra automaticamente via `fit()`.

### 3.2 Atalhos de Teclado e Gatilhos

> **Por que `Alt+Shift+T` no Linux:** No Chrome, reabrir aba é `Ctrl+Shift+T`, porém no Rustty ([src/input.rs](../src/input.rs)) `Ctrl+Shift+T` já é **Nova aba** (convenção padrão de terminais Linux) e `Ctrl+Shift+R` conflita com CLIs de IA. `Alt+Shift+T` mantém a letra `T` de abas, usa apenas 3 teclas e não conflita com o shell, GNOME/IBus ou CLIs de IA.

| Plataforma | Ação | Gatilho |
| --- | --- | --- |
| **Linux** | Nova aba | `Ctrl+Shift+T` (existente) |
| **Linux** | Recuperar última aba fechada | `Alt+Shift+T` |
| **macOS** | Nova aba | `⌘T` (existente) |
| **macOS** | Recuperar última aba fechada | `⌘Shift+T` (e `Alt+Shift+T`) |
| **Linux / macOS** | Recuperar última aba / recentes (mouse) | **Botão direito no `+`** (e na barra de abas) |

O atalho deve constar na tela **Keys** em [src/settings.rs](../src/settings.rs) e no [README.md](../README.md).

### 3.3 Restauração de Sessão e Recuperação Pós-Crash

Modos configuráveis (`restore` em `ui.conf`):

| Modo | Fechamento normal (botão `×` da janela) | Encerramento abrupto (crash / `SIGKILL` / queda de energia) |
| --- | --- | --- |
| **`crash`** *(padrão)* | Abre sessão nova com 1 aba. Pilha de *Fechadas recentemente* continua acessível. | Abre com 1 aba + exibe **banner não-bloqueante** `"Restore previous session?"` com `[Restore]` e `[Dismiss]`. |
| **`always`** *(Chrome "Continue where you left off")* | Reabre automaticamente todas as abas, ordem, aba ativa, `cwd` e labels da sessão anterior. | Reabre automaticamente **ou** exibe banner se a sessão crashou em menos de 10s do último boot (proteção contra crash loop). |
| **`off`** | Sempre inicia limpo (1 aba). Não grava snapshot de sessão; apenas mantém pilha em memória de abas fechadas na sessão atual. | Sempre inicia limpo. |

#### Diferenciação entre "Fechar janela" vs. "Fechar última aba"
- **Fechar janela com N abas** (`WindowEvent::CloseRequested` + confirmação em [src/confirm.rs](../src/confirm.rs) ou 1 aba fechada pela janela):
  - Persiste as `N` abas abertas como snapshot limpo (`clean=1`).
  - No modo `restore=always`, o diálogo de confirmação avisa que os processos em execução serão encerrados, mas as abas voltarão na próxima abertura.
- **Fechar abas uma a uma até a última (`Ctrl+Shift+W` / `exit`)**:
  - Cada aba fechada vai para `closed_tabs`.
  - Quando a última aba fecha, o Rustty encerra com 0 abas abertas (já que o usuário fechou tudo manualmente). Na próxima abertura, inicia com 1 aba limpa, mas todas as abas fechadas continuam disponíveis via `Alt+Shift+T` ou botão direito no `+`.

### 3.4 Banner de Recuperação Pós-Crash (UI GPU)
Quando um crash é detectado na inicialização:
- Renderizado como card flutuante no canto superior direito (logo abaixo da barra de título, usando o pipeline de overlay GPU / `GLASS_TOOLTIP`).
- **Não-bloqueante:** o usuário pode continuar digitando no terminal normalmente.
- Conteúdo compacto:
  ```text
  Rustty didn't shut down cleanly.     ×
  4 tabs from previous session
                 [Dismiss]  [Restore]
  ```
- Comportamento:
  - Clicar em **`[Restore]`**: restaura todas as abas da sessão crashada. Se a aba inicial aberta no boot ainda estiver intocada (sem input do usuário, sem título customizado), ela é substituída pelas abas restauradas; caso o usuário já tenha digitado nela, as abas restauradas são anexadas ao lado dela.
  - Clicar em **`[Dismiss]`** ou **`×`**: descarta o banner e move as abas da sessão crashada para o topo de `closed_tabs` (assim ainda podem ser recuperadas depois).

### 3.5 Botão Direito no `+` e Menu de Contexto na Barra de Abas
Reutilizando o padrão de card flutuante de [src/openwith.rs](../src/openwith.rs):
- **Botão direito no `+`** (ou na área vazia da barra de abas) abre o menu de recuperação ancorado acima do `+`:
  - `Reopen closed tab` (`Alt+Shift+T` / `⌘Shift+T`) *(esmaecido se a pilha estiver vazia)*
  - `──────────────────────`
  - **Seção `Recently closed`** (até 6 entradas mais recentes da pilha):
    - Cada linha exibe: `[ícone do agente/Rustty] <label ou title> · <~/.../dir>`
    - Clicar restaura **aquela aba específica** (removendo-a da pilha).
- **Botão direito sobre uma aba específica** abre o menu da aba:
  - `Reopen closed tab`
  - `──────────────────────`
  - `Duplicate tab` *(abre nova aba ao lado no mesmo `cwd`)*
  - `Rename tab` *(abre o editor inline existente `start_label_edit`)*
  - `Close tab`
  - `Close other tabs` *(desabilitado se só 1 aba)*
  - `Close tabs to the right` *(desabilitado se for a última aba)*
- Navegação por teclado idêntica ao `OpenWith`: `↑`/`↓`/`j`/`k`, `Enter`, `Esc`.

---

## 4. Arquitetura Técnica e Persistência

### 4.1 Localização e Formato (Zero novas dependências)
- **Linux:** `$XDG_STATE_HOME/rustty/` (fallback `~/.local/state/rustty/`).
- **macOS:** `~/Library/Application Support/rustty/state/` (fallback `~/.config/rustty/state/`).
- Permissões: diretório `0o700`, arquivos `0o600`.
- Layout multi-instância:
  - `sessions/<instance_id>.conf` — um arquivo por instância/janela, com `pid`, `proc_start`, `started_at`, `updated_at`, `clean`, `active`, `win_w`, `win_h`, `maximized` e seções `[tab]`.
  - `closed.conf` — pilha global persistida de abas fechadas (máx. 25), seções `[closed]`.
- Escrita atômica via `<target>.tmp.<pid>` + `std::fs::rename`.
- Debounce de 1,5s fora do hot path (`draw()` / `pty_loop()`), com flush síncrono na saída limpa.

### 4.2 Descoberta de `cwd`
1. **OSC 7 (`file://<host><path>`)** em [src/term.rs](../src/term.rs) → sinal instantâneo via `TermSignals.cwd`.
2. **Fallback no worker `rustty-poll`** em [src/app.rs](../src/app.rs) → lê `/proc/{pid}/cwd` (Linux) / `macos::process_cwd(pid)` (macOS) sem bloquear a UI.
3. **Captura na hora do fechamento** em `close_tab()`, antes do `SIGHUP` ao shell, com fallback para `tab.cwd` cacheado.

### 4.3 Detecção de Crash e Reuso de PID
- **Linux:** `/proc/{pid}/stat` (campo 22 = `starttime`) comparado com `proc_start`.
- **macOS:** `libc::kill(pid, 0)` + verificação do processo via `macos::process_command(pid)`.
- Arquivo com `clean=0` e processo morto → sessão crashada.
- Proteção contra crash loop: se `updated_at - started_at < 10s`, exibe o banner em vez de auto-restaurar.

---

## 5. Mapa de Alterações

- `src/session.rs` *(novo)* — modelos, persistência atômica `version=1`, detecção de PID/crash, `ClosedStack`, renderização do banner de crash e do menu de contexto da barra de abas.
- [src/lib.rs](../src/lib.rs) — exportar `pub mod session;`.
- [src/term.rs](../src/term.rs) — suporte a `OSC 7` + `TermSignals.cwd`.
- [src/input.rs](../src/input.rs) — `Input::ReopenTab` (`Alt+Shift+T` e `⌘Shift+T`).
- [src/settings.rs](../src/settings.rs) — `restore=crash|always|off` em `Ui`, linha no painel **Appearance**, atalho em `KEYS`.
- [src/confirm.rs](../src/confirm.rs) — mensagem adaptada quando `restore=always`.
- [src/app.rs](../src/app.rs) — ciclo de vida completo (boot restore, crash banner, `open_tab_at`, `reopen_closed_tab`, `tab_menu`, debounce de gravação, flush na saída limpa, `--no-restore`).
- [src/main.rs](../src/main.rs) — leitura de `--no-restore`.
