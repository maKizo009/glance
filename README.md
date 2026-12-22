# Glance

> **Percepção e controle de desktop Windows em texto estruturado para agentes de IA (MCP), escrito em Rust.**
>
> *O nome `Glance` é temporário e 100% configurável em runtime e no bundle de plugin via variável de ambiente `DESKTOP_AGENT_APP_NAME` (fallback `GLANCE_APP_NAME`).*

---

## 1. Introdução

O **Glance** é um servidor **MCP (Model Context Protocol)** nativo para **Windows 10/11 (x64)** desenvolvido em **Rust** que permite a agentes de IA (como o **Antigravity**) enxergar e operar aplicativos Windows de forma rápida, barata em tokens e previsível — **sem depender de streaming contínuo de vídeo nem de loops de screenshots em alta resolução**.

Em vez de enviar imagens da tela a cada clique, o Glance lê a estrutura real da interface gráfica via **Windows UI Automation (UIA)**, aplica poda inteligente, atribui **IDs curtos e estáveis** (`e1`, `e2`…), envia apenas **diffs mínimos** entre uma ação e outra e aciona **OCR local gratuito do próprio Windows (`Windows.Media.Ocr`)** automaticamente quando encontra áreas sem acessibilidade (canvas, SPAs com `Document` vazio, RDP, jogos) ou quando o agente pede visão da tela inteira (`scope="screen"`). O screenshot recortado com *Set-of-Marks* existe, mas fica reservado estritamente como último recurso visual.

---

## 2. Quais problemas ele vem para resolver

Agentes tradicionais de *Computer Use* enfrentam cinco dores recorrentes:

1. **Explosão de custo de tokens:** um único screenshot em 1080p consome entre ~1.000 e 3.000+ tokens de visão; em fluxos de 20–50 passos, o custo dispara facilmente para centenas de milhares de tokens. Streaming contínuo de vídeo (como no OpenAI Skydive) exige infraestrutura multimodal proprietária e consome ainda mais banda/custo.
2. **Latência alta e muitos turnos:** capturar imagem → codificar no encoder visual → adivinhar coordenadas `(x, y)` → clicar → errar por causa de escala DPI → repetir.
3. **Imprecisão em coordenadas e DPI:** monitores múltiplos e escalas de 125%/150% causam cliques deslocados quando o agente depende apenas de pixels.
4. **Cegueira de abordagens puramente estruturais:** usar apenas UIA falha em apps sem árvore de acessibilidade (PWAs/SPAs pesadas com `Document` vazio como WhatsApp Web, canvas/WebGL, áreas de desenho, acesso remoto RDP e jogos).
5. **Riscos de segurança e lotes cegos:** automações que executam 10 cliques sem verificar se o passo 3 funcionou, ou que não bloqueiam janelas sensíveis (o próprio app do agente, UAC, telas de senha/credenciais) e não permitem interrupção humana imediata.

---

## 3. Como funciona

```mermaid
flowchart LR
    AG["Agente de IA (ex.: Antigravity)"] -- "MCP stdio JSON-RPC" --> MCP["glance-mcp (tokio + rmcp)"]
    MCP --> POOL["Pool Sharded UIA (3 threads COM MTA)"]
    MCP --> INP["Pista Física (SendInput) + Pistas UIA por Janela"]
    MCP --> VIS["Visão Híbrida (PrintWindow + WinRT OCR + WIC JPEG)"]
    WIN["WinEventHook por PID"] -- "dirty flags / settle" --> POOL
    HOOK["Hook LL Mouse/Teclado"] -- "abort humano" --> INP
    POOL --> CORE["glance-core (arena, pruning, diff Merkle, fuzzy find)"]
    VIS --> CORE
    POOL <-- "COM CacheRequest" --> APPS["Apps Windows"]
    INP -- "Patterns / SendInput" --> APPS
```

### Pipeline técnico em destaque
- **Leitura em 1 chamada IPC (`CacheRequest`):** cada worker COM MTA consulta a subárvore e todas as propriedades relevantes (`ControlType`, `Name`, `Value`, estados, `BoundingRectangle`, `ScrollPattern`, `RuntimeId` e flags de patterns) em uma única chamada entre processos.
- **Pool sharded de 3 workers MTA + cache por janela:** cada `HWND` é roteado deterministicamente para um shard, permitindo observar e executar UIA Patterns em **janelas diferentes em paralelo real**, sem travar o servidor se um aplicativo congelar (supervisor com respawn automático por shard).
- **Arena contígua + IDs estáveis + Diff Merkle (`glance-core`):** nós ficam numa arena `Vec<ArenaNode>` amigável ao cache da CPU com strings curtas inline (`compact_str`). O pruning remove nós offscreen (exceto quando `include_offscreen=true`), colapsa containers vazios do Chromium/Electron, remove ícones `Image` decorativos e deduplica textos redundantes. Hashes `xxh3` em árvore Merkle permitem curto-circuito em **O(1)** quando nada mudou (~7 ns) e diffs mínimos de ~10–150 tokens.
- **Percepção híbrida em 3 camadas:**
  1. **UIA (`source="uia"` / `"auto"`):** padrão para apps nativos e formulários web.
  2. **OCR local nativo (`Windows.Media.Ocr`, custo zero de API):** disparado automaticamente em `Document` vazio ou buracos sem UIA (usando `PrintWindow` para ler a janela alvo mesmo coberta por outra), ou sob demanda via `source="ocr"` / `source="hybrid"` / `scope="screen"` (visão ampla do monitor inteiro).
  3. **Screenshot recortado (`capture`):** JPEG via WIC nativo com *Set-of-Marks* (fonte bitmap 5×7 embutida) e dedup por `dHash` perceptual, apenas quando solicitado explicitamente.
- **Estabilização isolada por PID (`SetWinEventHook`):** o servidor monitora eventos apenas do processo alvo (`PID`), sem chamadas COM no callback, evitando que um vídeo ou animação em outro app atrase a estabilização de uma ação.
- **Ações semânticas + entrada natural:** tenta UIA Patterns primeiro (`Invoke`, `SetValue`, `Toggle`, `Select`, `Expand`, `ScrollPattern`) e cai automaticamente para `SendInput` em espaço físico `Per-Monitor DPI Awareness V2` — com suporte a `pace="natural"` (curva Bézier no mouse + digitação caractere a caractere com cadência variável para disparar `onChange` do React, máscaras e autocomplete).

---

## 4. Funcionalidades

### 9 Tools MCP enxutas (`glance-mcp`)
| Tool | O que faz |
| :--- | :--- |
| `windows` | Lista janelas visíveis (filtra DWM *cloaked* e tool windows) com IDs `w1..`, foco, elevação/UIPI e status de bloqueio |
| `observe` | Retorna a tela em texto compacto ou diff (`source=auto\|uia\|ocr\|hybrid`, `scope=window\|screen\|region`, `include_offscreen`, `root_id`, `scroll_collect_pages`, `max_chars`) com métrica `coverage` e `hint` automático |
| `find` | Busca fuzzy sem acentos (`nucleo-matcher` + NFD) na árvore em cache sem despejar a tela inteira |
| `act` | Executa 1..N passos (`click`, `mouse_click`, `double_click`, `right_click`, `middle_click`, `hover`, `drag`, `invoke`, `toggle`, `select`, `expand`, `collapse`, `set_value`, `type`, `hotkey`, `scroll`, `scroll_to`, `scroll_into_view`, `focus`), com `pace=instant\|natural`, expectativas `expect` (*fail-fast*), notificações MCP de progresso, auto-detecção de novas janelas/diálogos e execução assíncrona (`async_job=true`) |
| `fill_form` | Preenche formulários a partir de pares `{label, value}` com casamento fuzzy, cadência configurável e verificação campo a campo |
| `navigate` | Abre URL na aba atual ou nova do navegador, aguarda título/URL estabilizar e já retorna o snapshot pronto |
| `read` | Lê texto completo ou fatiado de um elemento via `TextPattern`/`ValuePattern` (recusa campos `IsPassword`) |
| `wait` | Espera orientada a eventos: `appears`, `gone`, `changed` ou `job` (coleta resultado de `async_job`) |
| `capture` | Fallback visual último recurso: recorte JPEG via WIC com *Set-of-Marks* e detecção `dHash` |

### Segurança embutida no binário
- **Denylist rígida (imutável):** recusa observar ou agir sobre janelas do próprio **Antigravity** (impede autoaprovação de prompts), **UAC (`consent.exe`)**, **Windows Security / Credenciais (`CredentialUIBroker.exe`)** e **Tela de Bloqueio (`LockApp.exe`, `LogonUI.exe`)** — inclusive em cliques por coordenada via `scope="screen"` (`WindowFromPoint`).
- **Proteção de senhas:** campos `IsPassword=true` nunca têm seu valor lido ou retornado.
- **Abort humano instantâneo:** hooks de baixo nível (`WH_MOUSE_LL` / `WH_KEYBOARD_LL`) distinguem entrada física real de `SendInput` (`LLMHF_INJECTED`) e interrompem qualquer lote imediatamente se você mexer o mouse ou pressionar uma tecla.
- **Política para apps com privilégios administrativos (UIPI):**
  - `deny` *(padrão)*: bloqueia ações em janelas elevadas.
  - `password`: libera apenas mediante sessão temporária autenticada localmente no terminal via `glance-cli unlock --ttl 900` (hash `PBKDF2-HMAC-SHA256` 200k iterações + sessão assinada por HMAC; nunca trafega senhas no chat).
  - `allow-no-password`: opt-in explícito (`--i-understand-the-risks`) com aviso de segurança em toda ação elevada.
  - *Nota:* por imposição do kernel do Windows (UIPI), interagir com apps elevados exige também iniciar o servidor com elevação aprovada via UAC pelo usuário.
- **Auditoria local:** todas as ações são registradas em `%LOCALAPPDATA%\<slug>\audit.jsonl` (sem armazenar texto digitado).

### Benchmarks reais medidos
- **Microbenchmarks Criterion em árvore de 5.000 nós (`glance-core`):**
  - `prune_5000_nodes`: **880 µs** (< 1 ms)
  - `diff_unchanged_merkle`: **7,37 ns**
  - `format_snapshot`: **84,9 µs**
  - `fuzzy_find_5000`: **535 µs**
- **Testes ao vivo em apps reais (Windows 11):**
  - Formulário web (`httpbin.org/forms/post` no Brave): snapshot completo em **18 ms** (~446 tokens); preenchimento de 7 tipos de controles + envio + diff em **539 ms** (zero imagens).
  - YouTube no Brave: snapshot em **45 ms**; diff sem mudanças em **~6 tokens**.
  - WhatsApp Web (PWA com `Document` UIA vazio): fallback automático para OCR local em **~118–193 ms**, abrindo chat, enviando mensagem e fechando o app sem enviar uma única imagem.
  - Steam (auditoria completa de 109 DLCs do ETS2): leitura de biblioteca + preços promocionais exatos batendo **R\$ 0,00** de diferença com o total da Steam, sem screenshots.

---

## 5. Vantagens perante concorrentes

| Critério | **Glance** | **OpenAI Skydive** | **Computer Use por Screenshot (Vision)** | **Automação Python (PyAutoGUI / pywinauto)** |
| :--- | :--- | :--- | :--- | :--- |
| **Custo por passo** | **~10 a 600 tokens** (texto/diff) | Streaming contínuo de vídeo/áudio (preso à infra/assinatura OpenAI) | ~1.000 a 3.000+ tokens por imagem | Depende do wrapper; sem pruning/diff nativo |
| **Compatibilidade de modelos** | **Qualquer LLM** (inclusive modelos leves e rápidos só de texto) | Modelo proprietário exclusivo | Exige VLM com boa noção espacial | Geralmente frágil sem camada semântica |
| **Precisão de clique / DPI** | **Altíssima** (UIA Patterns + IDs estáveis + DPI V2) | Boa em UI dinâmica | Erros frequentes de pixel/DPI | Muito frágil a resolução/escala |
| **Latência local** | **~18–120 ms** (Rust nativo, LTO, `mimalloc`) | Tempo real (streaming) | Alta (encoding visual + retries) | 300–800 ms+ (IPC COM sem `CacheRequest`) |
| **Apps sem acessibilidade** | **OCR local gratuito** (`Windows.Media.Ocr`) + fallback visual sob demanda | Nativo (vídeo) | Nativo (imagem) | Falha sem OCR/visão |
| **Privacidade & Controle** | **100% local, open-source**, denylist rígida, abort humano, zero envio de vídeo/imagens por padrão | Vídeo do desktop enviado à nuvem | Screenshots enviados à nuvem a todo passo | Local, mas sem guardrails integrados |

---

## 6. Desvantagens (limitações atuais)

- **Apenas Windows 10/11 (x64) no momento:** utiliza diretamente COM/UI Automation, Win32 (`SendInput`, `SetWinEventHook`, `PrintWindow`, WIC) e WinRT (`Windows.Media.Ocr`). Não roda em Linux ou macOS.
- **Dependência da acessibilidade dos apps no modo UIA:** aplicativos que não implementam UIA corretamente (jogos, canvas WebGL, máquinas virtuais/RDP, certos PWAs) caem para OCR local — que é muito mais rápido e barato que visão em nuvem, mas não lê ícones sem texto (esses casos ainda pedem `capture` sob demanda).
- **Não é streaming de vídeo em tempo real:** para tarefas que exigem acompanhar animações contínuas a 30–60 fps (ex.: jogar um jogo de ação ou editar vídeo quadro a quadro), o modelo de vídeo contínuo ainda é superior.
- **Mouse/teclado físico continuam sendo recursos globais no Windows:** embora percepção e UIA Patterns rodem em paralelo entre várias janelas, ações físicas (`mouse_click`, `type`, `hotkey`) ainda compartilham o cursor/foco da sessão ativa do usuário.
- **Janelas de Administrador (UIPI):** o Windows bloqueia interação de processos comuns sobre apps elevados; liberar isso exige política configurada + execução elevada aprovada via UAC.
- **Build local necessário no MVP:** ainda não há instalador `.msi` ou binários assinados pré-compilados em Releases.

---

## 7. Pontos a melhorar (Roadmap)

- [ ] **Modo Headless verdadeiro:** suporte a execução em sessão Windows isolada (VM/Sandbox/RDP loopback) expondo o Glance via MCP Streamable HTTP para operar sem disputar o mouse do usuário.
- [ ] **Re-cache incremental de subárvore:** reconstruir apenas o ramo da árvore marcado como *dirty* em janelas gigantes (IDEs/navegadores com milhares de nós).
- [ ] **Entrada por voz nativa do Windows:** integrar `Windows.Media.SpeechRecognition` (WinRT) para comandos falados e interrupção por voz ao estilo Skydive.
- [ ] **Captura DXGI Desktop Duplication persistente + `Windows.Graphics.Capture`:** reduzir ainda mais o tempo de captura de regiões em janelas aceleradas por GPU.
- [ ] **Otimização PGO (Profile-Guided Optimization) e binários assinados:** publicar releases prontas no GitHub Actions com assinatura de código.
- [ ] **Suporte multiplataforma futuro:** backends dedicados para macOS (`AXUIElement` + Vision Framework) e Linux (`AT-SPI2`).

---

## 8. Instruções de uso

### Pré-requisitos (Windows 10/11 x64)
- **Rust stable** (`x86_64-pc-windows-msvc`) — via [rustup.rs](https://rustup.rs/)
- **Visual Studio Build Tools (C++)** + **Windows 10/11 SDK**
- Pacote de idioma OCR do Windows (já presente por padrão no idioma do sistema, ex.: `pt-BR` / `en-US`)

### 1. Clonar e compilar em modo Release
```powershell
git clone https://github.com/maKizo009/glance.git
cd glance

# Opção A: script auxiliar que localiza automaticamente MSVC (VS 2022 / VS 18) + Windows SDK
.\scripts\cargo-msvc.ps1 build --release --workspace

# Opção B: se o linker MSVC já estiver no PATH
cargo build --release --workspace
```

Os binários serão gerados em:
- `target\release\glance-mcp.exe` (servidor MCP stdio)
- `target\release\glance-cli.exe` (CLI de diagnóstico, benchmarks e segurança)

### 2. Instalar como plugin no Antigravity (e personalizar o nome)
Você pode manter `Glance` ou trocar o nome automaticamente via variável de ambiente `DESKTOP_AGENT_APP_NAME`:

```powershell
# Opcional: definir outro nome (propaga para plugin.json, mcp_config.json, ServerInfo e pastas de log/política)
$env:DESKTOP_AGENT_APP_NAME = "Glance"

# Gera os manifestos com o caminho absoluto da sua máquina e instala em ~/.gemini/config/plugins/<slug>
.\scripts\sync-brand.ps1 -InstallPlugin
```

> **Dica de fluidez no Antigravity:** para uma experiência contínua parecida com o Skydive, permita as tools do servidor `glance-desktop` nas configurações de aprovação de MCP do Antigravity (mantendo a denylist rígida e o abort humano sempre ativos no binário). Recomendamos usar modelos rápidos (como **Helium** / **Flash**) no loop de execução operacional.

### 3. Comandos úteis do `glance-cli`
```powershell
# Ver marca ativa, pastas e status de elevação
.\target\release\glance-cli.exe brand

# Listar janelas visíveis
.\target\release\glance-cli.exe windows

# Inspecionar uma janela em texto estruturado (+ contagem estimada de tokens e cobertura UIA)
.\target\release\glance-cli.exe dump --window "Bloco de Notas" --source auto

# Visão da tela inteira via OCR local
.\target\release\glance-cli.exe dump --scope screen

# Benchmark ao vivo contra linha de base de screenshots
.\target\release\glance-cli.exe bench --window "Brave" --runs 5

# Busca fuzzy sem acentos
.\target\release\glance-cli.exe find "configuracoes" --window "Configurações"
```

### 4. Configurar política para aplicativos como Administrador (opcional)
```powershell
# Ver política atual (padrão: deny)
.\target\release\glance-cli.exe admin-policy show

# Modo recomendado: proteção por senha local + sessão temporária (nunca cole senhas no chat!)
.\target\release\glance-cli.exe admin-policy set password
.\target\release\glance-cli.exe unlock --ttl 900
.\target\release\glance-cli.exe lock

# Modo sem senha (exige confirmação explícita dos riscos; emite avisos em toda ação elevada)
.\target\release\glance-cli.exe admin-policy set allow-no-password --i-understand-the-risks
```

### 5. Executar testes e benchmarks de núcleo
```powershell
.\scripts\cargo-msvc.ps1 test --workspace
.\scripts\cargo-msvc.ps1 bench -p glance-core --bench core_bench
```

---

## 9. Estrutura do repositório

```text
glance/
├── Cargo.toml                  # Workspace Rust + profile release (LTO fat, opt-level 3)
├── crates/
│   ├── glance-core/            # Núcleo puro (sem Win32): arena, pruning, diff Merkle, grid espacial, fuzzy search, segurança
│   ├── glance-win/             # Integração Windows: pool sharded UIA MTA, WinEventHook por PID, SendInput, OCR WinRT, WIC
│   ├── glance-mcp/             # Servidor MCP stdio (rmcp + tokio + mimalloc) com 9 tools
│   └── glance-cli/             # CLI de diagnóstico, benchmark e gestão de política administrativa
├── plugin/                     # Bundle de plugin para o Antigravity (plugin.json, mcp_config.json, SKILL.md, AGENTS.md)
├── scripts/
│   ├── cargo-msvc.ps1          # Wrapper Cargo com autodetecção do MSVC e Windows SDK
│   └── sync-brand.ps1          # Sincroniza DESKTOP_AGENT_APP_NAME e instala o plugin no Antigravity
└── fixtures/                   # Pasta para snapshots de teste/benchmark
```

---

## 10. Desenvolvedores

- **Idealização, direção de produto, testes e validação:** **Lucas Modesto**
- **Arquitetura e implementação assistida por IA:** desenvolvido em parceria com o agente **Antigravity** (Google DeepMind)

Distribuído sob a licença **MIT** — veja [LICENSE](LICENSE).
