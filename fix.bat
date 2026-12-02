@echo off
REM Fix R3v-code identifiers to R3v_code in all .rs files
powershell -Command "
$files = Get-ChildItem -Path src -Recurse -Filter '*.rs'
foreach ($$f in $$files) {
    $$content = Get-Content $$f.FullName -Raw
    if ($$content -match 'R3v-code') {
        $$newContent = $$content -replace 'R3v-code([A-Za-z])', 'R3v_code$$1'
        $$newContent = $$newContent -replace 'R3v-code([,}])', 'R3v_code$$1'
        Set-Content -Path $$f.FullName -Value $$newContent -NoNewline
        Write-Host 'Fixed: '$$f.Name
    }
}
"