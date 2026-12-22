[CmdletBinding()]
param([ValidateSet('next', 'latest')][string]$Tag = 'next')
$ErrorActionPreference = 'Stop'
node (Join-Path $PSScriptRoot 'release.mjs') $Tag
if ($LASTEXITCODE -ne 0) { throw 'npm release failed' }
