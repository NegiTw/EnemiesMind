$ErrorActionPreference = "Stop"
$Host.UI.RawUI.WindowTitle = "EnemiesMind v0.1.0 Local Inference Server (127.0.0.1:9110)"
Set-Location "D:\SlayTheSpireMind_Sim\python\enemiesmind_server"
Write-Host "Starting EnemiesMind v0.1.0 server on http://127.0.0.1:9110 ..." -ForegroundColor Yellow
& "D:\SlayTheSpireMind_Sim\.venv\Scripts\python.exe" "server.py" @args
