# Spec: Mobile PWA Companion (Tailscale HTTPS + Web Push) — Rustty

> Especificação técnica e de produto do companion mobile embutido no Rustty: acesso às sessões abertas de CLIs de IA pelo Android e iOS (16.4+) sobre Tailscale HTTPS, com renderização direta da grade real do terminal e notificações Web Push ponta a ponta.

---

## 1. Visão Geral e Princípios

O Mobile PWA permite acompanhar e interagir com todas as abas abertas no Rustty (Claude, Codex, Antigravity, Cursor, Grok, Kiro e shells) a partir do celular, sem relay externo, sem conta em nuvem e sem instalar app de loja.

A implementação segue rigorosamente a filosofia zero-bloat do Rustty:

1. **Zero overhead no hot path quando desativado:** `RemoteHub::is_enabled()` executa apenas um `AtomicBool::load(Ordering::Relaxed)` em `pty_loop` — sem alocações, locks ou sockets em segundo plano.
2. **Rust puro, sem `tokio` e sem `openssl`:** servidor HTTP/1.1 + WebSocket (RFC 6455 via `tungstenite`) bloqueante em threads dedicadas; criptografia Web Push (VAPID ES256 + `aes128gcm`) usando `p256`/`aes-gcm`/`hkdf` e envio via `ureq` (rustls).
3. **Zero redimensionamento do PTY do desktop:** o celular nunca envia `TIOCSWINSZ`. A tela exibida no mobile é renderizada server-side a partir da grade real já parseada pelo `vte` em `Term`.
4. **Segurança local por padrão:** nunca faz bind em `0.0.0.0`. Escuta estritamente em `127.0.0.1:<remote_port>` (padrão `7681`) atrás do `tailscale serve --https=8443` ou, apenas em fallback HTTP explícito, no IP `100.x.y.z` da tailnet.

---

## 2. Arquitetura e Módulos

| Arquivo | Responsabilidade |
| --- | --- |
| [src/remote/mod.rs](../src/remote/mod.rs) | `RemoteHub`, `RemoteServer`, `RemoteCommand`, `WizardStep`, `MobileQrMode`, geração/persistência/rotação do token, cache de QR code, filas limitadas por cliente WebSocket (`WS_QUEUE_CAPACITY = 128`). |
| [src/remote/http.rs](../src/remote/http.rs) | Servidor HTTP/1.1 + upgrade RFC 6455 (`/api/ws`), entrega dos assets embutidos (`include_str!`/`include_bytes!`), autenticação Bearer/query, validação de agentes instalados e rotas REST. |
| [src/remote/tailscale.rs](../src/remote/tailscale.rs) | Detecção via `tailscale status --json`, contagem de peers mobile (`android`/`ios`) online/offline, configuração de `tailscale serve --bg --https=8443`, captura concorrente de stdout/stderr para URL de aprovação e elevação via Polkit (`pkexec`) no Linux. |
| [src/remote/push.rs](../src/remote/push.rs) | Geração/persistência de chaves VAPID (`vapid.json`), assinatura JWT ES256 (RFC 8292), criptografia `aes128gcm` (RFC 8291), envio assíncrono em thread dedicada e limpeza automática em HTTP `404`/`410`. |
| [src/remote/qr.rs](../src/remote/qr.rs) | Renderização de QR code em meio-bloco Unicode (`' '`, `'▀'`, `'▄'`, `'█'`) com quiet zone de 1 módulo usando a crate `qrcode` (`EcLevel::L`). |
| [src/term.rs](../src/term.rs) | `Term::render_remote_html(max_scrollback)` — serializa a grade real do terminal (truecolor RGB, bold/dim/italic/underline/reverse, isolamento de alt-screen, cursor bloco cobre `<span class="cur">`) sem vazamento de sequências Kitty APC/DCS/OSC. |
| [src/limits.rs](../src/limits.rs) | `installed_agents()` — reutiliza a detecção local de CLIs para filtrar quais modelos o PWA oferece em `+ Nova sessão`. |
| [src/settings.rs](../src/settings.rs) | `render_mobile()` — popover guiado ancorado no canto superior direito (`origin_row = 0`) com wizard de 3 etapas e layout automático vertical/horizontal para janelas baixas. |
| [src/gpu/glass.wgsl](../src/gpu/glass.wgsl) / [src/gpu/glass.rs](../src/gpu/glass.rs) / [src/gpu/mod.rs](../src/gpu/mod.rs) | Ícone vetorial SDF `ICON_PHONE` na barra superior (modos Glass e opaco). |
| [src/titlebar.rs](../src/titlebar.rs) / [src/app.rs](../src/app.rs) | `TitleHit::Mobile` ao lado de **AI Limits**, atalho `Ctrl+Shift+M`, tint de status (neutro / cobre / esmeralda `#34D399`), preservação do fundo branco opaco `#FFFFFF` do QR no modo Glass e integração com `emit_tab_alert`. |
| [assets/pwa/](../assets/pwa/) | Shell estático embutido sem CDNs externas (`index.html`, `style.css`, `app.js`, `sw.js`, `manifest.webmanifest`, `icon-192.png`, `icon-maskable.svg`, `icon-maskable-192.png`, `icon-maskable-512.png`). |

---

## 3. Modelo de Segurança

- **Bind restrito:** `http::bind_localhost` vincula apenas `127.0.0.1:<remote_port>` (com fallback efêmero se a porta já estiver em uso por outra janela). O bind no IP `100.x.y.z` ocorre somente se o usuário optar pelo fallback HTTP (`Skip (HTTP, no Push)`).
- **Token criptográfico:** 128 bits (`16` bytes aleatórios via `OsRng`) codificados em base64url sem padding (22 caracteres para manter o QR compacto), persistidos atomicamente com permissão `0o600` em:
  - Linux: `$XDG_STATE_HOME/rustty/remote/token` (ou `~/.local/state/rustty/remote/token`)
  - macOS: `~/Library/Application Support/rustty/remote/token`
- **Comparação em tempo constante:** `constant_time_eq` em todas as rotas `/api/*` (exceto `/api/health`).
- **Rotação instantânea:** `[Rotate]` substitui o token em disco, invalida o cache de QR e desconecta imediatamente todos os clientes WebSocket ativos.
- **Allowlist de agentes em `POST /api/tabs`:** valida o nome via `parse_agent_name` e `hub.is_agent_available(agent)` — agentes não instalados retornam HTTP `400`.
- **Elevação Polkit segura (`authorize_operator_pkexec`):** valida `USER`/`LOGNAME` aceitando apenas `[A-Za-z0-9._-]` antes de executar `/usr/bin/pkexec tailscale set --operator=<user>`.

---

## 4. API HTTP e WebSocket

Assets estáticos públicos (sem token): `/`, `/style.css`, `/app.js`, `/sw.js`, `/manifest.webmanifest`, `/icon-192.png`, `/icon-512.png`, `/icon-maskable-192.png`, `/icon-maskable-512.png`, `/icon.svg`, `/api/health`.

`/sw.js` e `/manifest.webmanifest` são sempre servidos com `Cache-Control: no-store`.

Endpoints autenticados (`Authorization: Bearer <token>` ou query `?token=<token>` para upgrade WebSocket):

| Método | Rota | Descrição |
| --- | --- | --- |
| `GET` | `/api/state` | Snapshot completo: `host`, `tabs`, `limits`, `available_agents`, `vapid_public_key`, `push_subscribers`. |
| `POST` | `/api/tabs` | Abre uma nova aba (shell ou agente instalado) com expansão opcional de `~/` em `cwd`. Retorna `202` ou `400` (`agent not installed`). |
| `GET` | `/api/tabs/:id/screen` | Retorna `{ tab_id, cols, rows, html, text }` da aba a partir de `Term::render_remote_html`. |
| `POST` | `/api/tabs/:id/input` | Envia bytes crus (`data`) ou texto (`text`, com `\r` se `enter: true`) diretamente ao PTY da aba. |
| `POST` | `/api/tabs/:id/focus` | Foca a aba correspondente no desktop. |
| `DELETE` | `/api/tabs/:id` | Fecha a aba no desktop. |
| `POST` | `/api/push/subscribe` | Registra uma assinatura Web Push (`endpoint`, `keys.p256dh`, `keys.auth`). |
| `POST` | `/api/push/unsubscribe` | Remove uma assinatura Web Push pelo `endpoint`. |
| `POST` | `/api/push/test` | Envia uma notificação Web Push de teste a todos os dispositivos inscritos. |
| `GET` | `/api/ws` | Upgrade WebSocket (RFC 6455). Eventos do servidor: `state`, `screen`, `alert`. |

---

## 5. Tailscale HTTPS e Wizard Guiado (`WizardStep`)

O popover superior direito (`Ctrl+Shift+M` ou ícone de smartphone) conduz o usuário em 3 etapas:

```text
Off -> Checking
  ├── !tailscale.installed            -> InstallTailscale (1/3)
  ├── !tailscale.running              -> ConnectTailscale (1/3)
  ├── serve_operator_cmd.is_some()    -> NeedsOperator    (2/3: [Authorize] via pkexec, [Copy cmd], [Check], [Skip])
  ├── serve_enable_url.is_some()      -> EnableServe      (2/3: [Open Tailscale] com polling automático, [Check now], [Skip])
  ├── serve_error.is_some()           -> ServeError       (2/3: [Retry], [Skip])
  └── serve_https_url.is_some()|skip  -> Ready            (3/3: status do celular, QR [Pair|Android|iOS], [Copy|Rotate|Test/HTTPS|Off])
```

- **Polling de aprovação (`start_enable_poll`):** após abrir o link `https://login.tailscale.com/f/serve?...`, uma thread dedicada verifica o `tailscale serve` periodicamente até `Ready`, `NeedsOperator` ou `Error`.
- **Fallback automático de layout do QR:** quando a janela é alta o suficiente, o QR é exibido abaixo da lista de passos; em janelas curtas, o popover muda automaticamente para layout lado a lado (informações à esquerda, QR à direita).
- **Status do celular:** `refresh_peers()` consulta `tailscale status --json` fora da thread de UI para exibir se há um peer Android/iOS online na tailnet.

---

## 6. Web Push e Persistência

- **Chaves VAPID:** geradas uma única vez em P-256 (`vapid.json`, permissão `0o600`).
- **Assinaturas:** salvas atomicamente em `push-subs.json` (`0o600`).
- **Entrega:** disparada em `emit_tab_alert` (Linux e macOS) quando uma aba fora de foco conclui ou pede atenção. Cada payload é cifrado com `aes128gcm` (RFC 8291) e autenticado com JWT ES256 (RFC 8292).
- **Limpeza:** respostas HTTP `404` ou `410` do push service removem automaticamente a assinatura expirada.

---

## 7. PWA Embutido, Service Worker e Ícones Adaptativos

- **Autenticação por fragmento:** o QR aponta para `<base_url>/#t=<token>`, garantindo que o token nunca seja enviado em logs de requisição HTTP. O app armazena o token localmente e limpa o hash da URL.
- **Instalação nativa:** `beforeinstallprompt` é capturado no topo de `assets/pwa/app.js` para liberar o botão **`↓`** em 1 toque no Chrome Android (com fallback guiado no iOS/outros navegadores).
- **Atualização:** o botão **`↻`** no topo executa `reg.update()` no Service Worker e recarrega estado/WebSocket.
- **Service Worker (`rustty-pwa-v8`):** faz cache apenas do shell estático (`/` e assets visuais), nunca cacheia `/api/*` nem `/manifest.webmanifest`, e trata `push` + `notificationclick` abrindo diretamente a aba (`/?tab=<id>`).
- **Ícones `maskable` e splash screen (Android / iOS):**
  - [assets/pwa/icon-maskable.svg](../assets/pwa/icon-maskable.svg) remove o recorte/borda do squircle e mantém o fundo Liquid Glass full-bleed (`#0b0d12`) com o glifo `> █` centralizado na safe zone (`scale(0.92)`).
  - Rasterizado em `icon-maskable-192.png` e `icon-maskable-512.png` (RGB 100% opacos).
  - [assets/pwa/manifest.webmanifest](../assets/pwa/manifest.webmanifest) declara `background_color: "#0b0d12"` e aponta tanto `purpose: "any"` quanto `purpose: "maskable"` exclusivamente para os ícones full-bleed `?v=2`, garantindo encaixe limpo no Android One UI / Adaptive Icons e na splash screen.
