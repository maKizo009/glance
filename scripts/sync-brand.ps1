param(
    [string]$AppName = $(if ($env:DESKTOP_AGENT_APP_NAME) { $env:DESKTOP_AGENT_APP_NAME } elseif ($env:GLANCE_APP_NAME) { $env:GLANCE_APP_NAME } else { "Glance" }),
    [switch]$InstallPlugin
)

$ErrorActionPreference = "Stop"
$slug = ($AppName.ToLowerInvariant() -replace '[^a-z0-9]+', '-').Trim('-')
if ([string]::IsNullOrWhiteSpace($slug)) {
    throw "Nome invalido: '$AppName'"
}

$root = Split-Path -Parent $PSScriptRoot
$pluginDir = Join-Path $root "plugin"
$binPath = Join-Path $root "target\release\glance-mcp.exe"

Write-Host "Sincronizando marca: Display='$AppName' | Slug='$slug'"

# 1. plugin.json
$pluginJson = [ordered]@{
    name             = $slug
    displayName      = $AppName
    version          = "0.1.0"
    description      = "$AppName`: percepcao e controle de desktop Windows em texto estruturado (UIA + OCR local + fallback visual) com baixa latencia e economia de tokens."
    suggestedPrompts = @(
        "Liste as janelas abertas no Windows e descreva a janela em foco",
        "Abra o Bloco de Notas, escreva um resumo e salve o arquivo",
        "Encontre o botao de configuracoes na janela ativa usando texto estruturado"
    )
}
$pluginJson | ConvertTo-Json -Depth 4 | Set-Content -Path (Join-Path $pluginDir "plugin.json") -Encoding UTF8

# 2. mcp_config.json
$mcpConfig = [ordered]@{
    mcpServers = [ordered]@{
        "$slug-desktop" = [ordered]@{
            command = $binPath
            args    = @()
            env     = [ordered]@{
                DESKTOP_AGENT_APP_NAME = $AppName
            }
        }
    }
}
$mcpConfig | ConvertTo-Json -Depth 5 | Set-Content -Path (Join-Path $pluginDir "mcp_config.json") -Encoding UTF8

if ($InstallPlugin) {
    $dest = Join-Path $env:USERPROFILE ".gemini\config\plugins\$slug"
    if (!(Test-Path $dest)) {
        New-Item -ItemType Directory -Path $dest -Force | Out-Null
    }
    Copy-Item -Path (Join-Path $pluginDir "*") -Destination $dest -Recurse -Force
    Write-Host "Plugin instalado em: $dest"
}
