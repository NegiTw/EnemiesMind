@echo off
title EnemiesMind v0.1.0 Local Inference Server (127.0.0.1:9110)
cd /d D:\SlayTheSpireMind_Sim\python\enemiesmind_server
echo Starting EnemiesMind v0.1.0 server on http://127.0.0.1:9110 ...
D:\SlayTheSpireMind_Sim\.venv\Scripts\python.exe server.py %*
pause
