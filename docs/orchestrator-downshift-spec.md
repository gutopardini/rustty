# Spec (Intenção de Desenvolvimento): Orquestração Multi-Agente & Integração Downshift — Rustty

> Documento exploratório / RFC de intenção para evoluir o Rustty de um terminal observacional de CLIs de IA para um **Control Plane nativo, composável e *quota-aware***, integrando otimização determinística de tokens/roteamento (no modelo do **Downshift** de Tiago Vilas Boas) e gestão leve de frota multi-agente.
>
> **Status:** Rascunho de intenção (aguardando estudo aprofundado do Downshift e validação de escopo antes da implementação).

---

## 1. Objetivo e Motivação

Hoje o Rustty já concentra boa parte da telemetria mais difícil de um ambiente multi-agente:
- Identificação real de processos de agentes via `/proc` e `tcgetpgrp` ([src/agent.rs](../src/agent.rs)) — Claude, Codex, Antigravity (`agy`), Cursor, Grok e Kiro.
- Descoberta de `session_id` e retomada segura de conversas ([src/session.rs](../src/session.rs)).
- Agregação multi-provider de cotas `7d` + `5h` com níveis de saúde `Ok` / `Warn` (<45%) / `Crit` (<20%) ([src/limits.rs](../src/limits.rs)).
- Máquina de estados por aba (`Idle` / `Working` / `Attention`) com notificações Wayland clicáveis ([src/activity.rs](../src/activity.rs)).
- Isolamento de processos por aba em `systemd` user scopes ([src/scope.rs](../src/scope.rs)).
- Leitura local de transcripts ativos ([src/copy.rs](../src/copy.rs)) e *ring buffer* fora do *hot path* para a Intel NPU ([src/npu/mod.rs](../src/npu/mod.rs)).

Porém, hoje essa camada atua em modo **puramente passivo**. Ao mesmo tempo, o ecossistema de agentes no terminal se fragmentou em duas outras frentes desconexas:
1. **Eficiência determinística no harness (ex: Downshift):** compacta outputs verbosos (`git`, testes, builds) antes de entrarem no contexto do LLM e roteia subagents para modelos/esforços menores sem LLM no loop — mas é **cega às cotas reais cross-provider** e não possui HUD nativo.
2. **Orquestradores de frota (cmux, Conductor, Vibe Kanban):** resolvem paralelismo (`git worktree`), *Approval Inbox* (fim do *tab hunting*) e *handoff* entre agentes — mas frequentemente sacrificam a leveza nativa do terminal ou acoplam a interface a sidebars/boards fixos.

**Intenção:** fechar o *loop* entre essas três camadas preservando rigorosamente a filosofia do Rustty:
- **Zero bloat em dependências** ([Cargo.toml](../Cargo.toml)).
- **Zero I/O ou bloqueio no hot path** de renderização GPU (`wgpu`) e parser VTE.
- **"Your session, without the noise"** ([design-system/rustty/MASTER.md](../design-system/rustty/MASTER.md)): zero sidebars permanentes; terminal 100% livre em repouso e controles em HUD flutuante *Glass* sob demanda.
- **Fail-open por padrão:** se qualquer hook, bridge ou camada de orquestração falhar, o terminal e os CLIs de IA continuam operando sem interrupção.

---

## 2. Decisão Arquitetural Base (Composável Primeiro)

A intenção prioriza uma abordagem **composável (Modelo A → evolução opcional para Modelo B)** em vez de transformar o Rustty em uma IDE/Kanban monolítica:

- **O Rustty é o *Control Plane* e o *HUD*:** expõe estado local (cotas, abas, agentes, saúde) e aceita eventos/comandos locais (status tipado, métricas de economia, foco/criação de abas).
- **Compactação e roteamento acontecem na camada de harness (estilo Downshift):** nunca mutilando o PTY visível ao humano. O humano continua vendo a saída limpa no terminal; o LLM recebe o output compactado e a rota de modelo via hooks determinísticos do harness.
- **Avaliação pendente (pós-estudo do Downshift):** decidir se a Fase 1 apenas **integra o binário externo `downshift`** via bridge/socket (menor manutenção de adapters por harness) ou se o Rustty também embarca um binário auxiliar nativo em Rust (`rustty-hook` / `rusttyctl`).

---

## 3. Escopo Faseado e Não-Objetivos

### Fase 1 — Ponte *Quota-Aware* & HUD de Eficiência (MVP)
- Publicação atômica do estado de pressão de cota do Rustty (`~/.local/state/rustty/routing-state.json` ou Unix socket) com `provider`, `health` (`ok|warn|crit`), percentuais `7d`/`5h` e modo de marcha escolhido pelo usuário (`auto|eco|off`).
- Ingestão assíncrona (fora do *render path*, no mesmo padrão de [src/limits.rs](../src/limits.rs)) de métricas locais de eficiência (ex: `events.jsonl` do Downshift ou drop-in compatível): tokens economizados, taxa de compactação e subagents roteados.
- Expansão do popover **AI Limits** (`Ctrl+Shift+L`) para exibir o bloco compacto **Downshift** (`[auto · eco]`, economia da sessão e tag `↳ mini` em provedores sob *downshift* ativo).
- Configuração persistida em `ui.conf` (`downshift=auto|eco|off`).

### Fase 2 — *Fleet & Attention Inbox* + Abas em `git worktree`
- Contrato local de eventos de ciclo de vida de agentes (via hooks dos harnesses ou CLI `rusttyctl`), distinguindo explicitamente:
  - `Working { progress? }`
  - `WaitingApproval { tool, summary }` *(novo estado em [src/activity.rs](../src/activity.rs))*
  - `Done { summary? }`
  - `Failed { reason? }`
- Novo pill discreto no canto superior direito (ao lado do `AI Limits`) com contador âmbar/cobre apenas quando há agentes aguardando aprovação.
- Overlay flutuante **Fleet & Attention Inbox** (`Ctrl+Shift+I`) no estilo *command palette* em vidro:
  - Lista agentes/abas ativos com worktree, status, economia de tokens e motivo do bloqueio.
  - Navegação 100% teclado (`1`–`9` para saltar, `Esc` para fechar).
- Criação opcional de aba acoplada a um `git worktree` isolado (tag discreta `wt/<branch>` na aba inferior), tirando proveito do `systemd` scope já existente em [src/scope.rs](../src/scope.rs) para isolamento de processo e limpeza segura.

### Fase 3 — *Multi-LLM Handoff* & Classificação Local (Exploração Futura)
- **Handoff determinístico entre abas/agentes** (`h` no Fleet Inbox): quando um provider entra em `Crit` (ex: Claude `5h` < 20%), extrair um pacote enxuto (`git status`, `git diff --stat`, últimos blocos relevantes do `TranscriptCache` em [src/copy.rs](../src/copy.rs)) e abrir/injetar em uma nova aba de outro agente folgado (ex: Codex ou Antigravity) via [src/pty.rs](../src/pty.rs).
- **NPU local (Linux / Intel NPU):** explorar classificação leve offline de complexidade/erro aproveitando o pipeline assíncrono de [src/npu/mod.rs](../src/npu/mod.rs), mantendo latência de milissegundos e custo zero de API.

### Não-Objetivos Explícitos
- **Não** adicionar sidebars permanentes, colunas Kanban fixas ou painéis que reduzam a largura útil do terminal em repouso.
- **Não** interceptar ou reescrever o stream visual do PTY para compactar texto exibido ao usuário.
- **Não** trocar o modelo no meio de uma conversa ativa do agente (quebra *prompt caching* e pode aumentar o custo); qualquer troca de marcha ocorre apenas na fronteira de **subagent** ou de **nova tarefa/aba**.
- **Não** depender de chamadas extras de LLM no loop para decidir roteamento ou compactação.

---

## 4. Direção Visual e Experiência do Usuário (UX)

Toda a interface segue a gramática já estabelecida em [design-system/rustty/MASTER.md](../design-system/rustty/MASTER.md) e reutiliza os primitivos GPU de `src/gpu/glass.rs` (`GLASS_LIMITS_CARD`, `GLASS_DIVIDER`, `GLASS_BUTTON`, `GLASS_DOT`, `GLASS_TAB_STATUS`), com **custo zero de renderização quando os overlays estão fechados**.

### Nível 0 — Repouso (*Ambient*, 95% do tempo)
```text
┌─────────────────────────────────────────────────────────────────────────┐
│                             [>] Git                        [📥¹][❖][⚙][×] │
│                                                                         │
│                        (100% terminal livre)                            │
│                                                                         │
├────────────────┬──────────────────────────┬─────────────────────┬───────┤
│ [>] Git      × │ ✳ Claude Code  wt/auth × │ ◉ Codex • wt/fix  × │ Λ ... │
│                │ ▀▀▀▀▀▀▀ (trabalhando)    │ ▀▀▀▀▀▀▀▀ (aprovar!) │       │
└────────────────┴──────────────────────────┴─────────────────────┴───────┘
```
- **Top-right:** apenas 1 pill circular adicional (*Fleet/Inbox*) à esquerda do `AI Limits`; o badge numérico âmbar só aparece se `waiting_approval_count > 0`.
- **Barra de abas inferior:**
  - Tag discreta (`wt/<branch>`) exibida apenas quando a aba está em um `git worktree` secundário.
  - Borda inferior semântica: barra deslizante na cor da marca = `Working`; borda sólida suave = `Done`; ponto âmbar + borda âmbar = `WaitingApproval`.

### Nível 1 — Popover *AI Limits + Downshift* (`Ctrl+Shift+L`)
- Reaproveita o mesmo card *frosted glass* com borda iridescente de [src/limits.rs](../src/limits.rs):
  - **Coluna esquerda (abaixo do título):** linha separadora sutil + `Downshift [auto · eco]` (clicável para ciclar `auto` → `eco` → `off`) + 2 métricas discretas (`<N> tokens saved (-X%)` e `<K> subagents routed`).
  - **Coluna direita (provedores):** mantém as barras `7d` + `5h`; provedores com *downshift* ativo exibem uma marcação discreta (`↳ mini` / `↳ eco`) sob o percentual.

### Nível 2 — *Fleet & Attention Inbox* (`Ctrl+Shift+I`)
- Overlay único centralizado em vidro fosco, alinhado em grade de células monoespaçadas:
  - **Cabeçalho:** `Fleet · <N> agents`, pill `<M> awaiting approval` (se houver) e legenda de atalhos `[1-9] jump  [h] handoff  [esc] close`.
  - **Linhas (1 por aba/agente):** `[índice] [ícone] [agente] [branch/wt] [status / progresso / comando aguardando aprovação] [economia de tokens ou ação rápida Jump/Handoff]`.
  - **Rodapé (1 linha):** estado global do *Quota guard* e total de tokens compactados no dia.

---

## 5. Contratos Técnicos Preliminares

### 5.1 Estado Exportado pelo Rustty (`routing-state.json`)
Gravado atomicamente (`<arquivo>.tmp.<pid>` → `rename`, permissão `0o600`) somente quando houver mudança de faixa ou modo (nunca no loop de frame):

```json
{
  "version": 1,
  "updated_at": 1797773500,
  "mode": "auto",
  "providers": {
    "claude": { "health": "ok", "p7d": 84, "p5h": 76, "recommended_tier": "normal" },
    "codex":  { "health": "warn", "p7d": 39, "p5h": 18, "recommended_tier": "eco" },
    "gemini": { "health": "ok", "p7d": 75, "p5h": 62, "recommended_tier": "normal" }
  }
}
```

### 5.2 Canal de Entrada (Eventos & Telemetria)
Duas opções complementares a validar na implementação:
1. **Leitura passiva de telemetria (Fase 1):** observar por `stat` (a cada ~15–30s ou ao abrir o popover) o arquivo local de eventos do Downshift (ex: `events.jsonl`) ou um arquivo drop-in `~/.local/state/rustty/downshift.json` — zero daemons extras.
2. **Unix Domain Socket local + `rusttyctl` (Fase 2):** socket em `$XDG_RUNTIME_DIR/rustty-<pid>.sock` (exposto ao shell da aba via variável `RUSTTY_SOCK` e `RUSTTY_TAB_ID` em [src/pty.rs](../src/pty.rs)) permitindo que hooks de harness sinalizem instantaneamente `WaitingApproval`, `Done`, `SubagentRouted` ou solicitem foco/abertura de aba.

### 5.3 Mapa Provável de Módulos no Rustty
- `src/limits.rs` — exportar snapshot reduzido (`routing-state.json`) + ler resumo de economia/roteamento + renderizar bloco `Downshift` no popover existente.
- `src/activity.rs` — evoluir `TabStatus` para diferenciar `Attention::Done` vs `Attention::Approval { detail }`.
- `src/pty.rs` — injetar `RUSTTY_TAB_ID` e `RUSTTY_SOCK` (quando IPC estiver ativo) no `shell_environment`.
- `src/fleet.rs` *(novo, Fase 2)* — estado agregado da frota, *Attention Inbox* GPU overlay, detecção de `git worktree` (fora do hot path, no worker `rustty-poll`) e ações de `Jump` / `Handoff`.
- `src/ipc.rs` *(novo, Fase 2)* — listener leve em Unix socket (std `UnixListener`, zero crates novas) enviando eventos pelo `EventLoopProxy` existente.
- `src/settings.rs` — opção `downshift=auto|eco|off` em `ui.conf` e novos atalhos em `KEYS`.

---

## 6. Riscos, Segurança e Pontos a Validar Pós-Estudo do Downshift

Antes de congelar esta spec para implementação, validar ao estudar o **Downshift** (`tiagovilasboas/downshift-ai`) em detalhe:

1. **Formato exato de configuração e telemetria do Downshift:** verificar schema real de `policy.json`, `events.jsonl`, flags de CLI e se já existe suporte a *overrides* dinâmicos por arquivo/env sem precisar alterar o código-fonte do Downshift.
2. **Cobertura real por harness:** mapear quais harnesses hoje suportam hooks de `SubagentStart`, `PreToolUse` e `PermissionRequest` (Claude Code vs Codex vs Antigravity `agy` vs Cursor vs Grok) e definir o fallback *fail-open* para cada um.
3. **Estratégia de integração (Externo vs Nativo):** decidir se o Rustty deve apenas consumir/alimentar o `downshift` instalado pelo usuário (via bridge/config) ou oferecer uma implementação própria em Rust no mesmo repositório.
4. **Higiene de *Prompt Caching*:** confirmar que nenhuma política de *quota-aware downshift* troca o modelo de uma thread principal em andamento, atuando estritamente na criação de subagents ou novas sessões.
5. **Segurança do IPC local:** socket com permissão `0o600` em diretório privado do usuário; comandos recebidos via `rusttyctl` nunca executam comandos arbitrários no shell sem consentimento ou fora da whitelist de ações de aba/notificação.
