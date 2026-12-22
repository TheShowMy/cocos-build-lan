[CmdletBinding()]
param([switch]$SkipBuild)
$ErrorActionPreference = 'Stop'
$action = if ($SkipBuild) { 'pack' } else { 'build' }
node (Join-Path $PSScriptRoot 'release.mjs') $action
if ($LASTEXITCODE -ne 0) { throw 'npm package build failed' }
