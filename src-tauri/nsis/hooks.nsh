; Ember NSIS installer hooks.
; Cleans up the per-user `ember` CLI copy and removes `%LOCALAPPDATA%\Ember\bin`
; from the current user's PATH (`HKCU\Environment\Path`) when Ember is uninstalled.

!macro NSIS_HOOK_POSTUNINSTALL
  ; Remove the per-user CLI copy and helper metadata files.
  Delete "$LOCALAPPDATA\Ember\bin\ember.exe"
  Delete "$LOCALAPPDATA\Ember\bin\ember-cli.version"
  Delete "$LOCALAPPDATA\Ember\app-path"
  RMDir "$LOCALAPPDATA\Ember\bin"

  ; Remove `$LOCALAPPDATA\Ember\bin` from HKCU\Environment\Path without expanding
  ; other REG_EXPAND_SZ entries (such as %USERPROFILE%), then broadcast change.
  nsExec::ExecToLog 'powershell.exe -NoProfile -NonInteractive -WindowStyle Hidden -Command "$target = [System.IO.Path]::Combine($env:LOCALAPPDATA, ''Ember'', ''bin'').TrimEnd(''\'').ToLowerInvariant(); $unexp = ''%localappdata%\ember\bin''; $k = [Microsoft.Win32.Registry]::CurrentUser.OpenSubKey(''Environment'', $true); if ($k) { $cur = $k.GetValue(''Path'', '''', [Microsoft.Win32.RegistryValueOptions]::DoNotExpandEnvironmentNames); if ($cur) { $parts = $cur -split '';'' | Where-Object { $n = $_.Trim().Trim(''"'').TrimEnd(''\'').ToLowerInvariant(); $n -ne '''' -and $n -ne $target -and $n -ne $unexp }; $next = $parts -join '';''; if ($next -ne $cur) { $k.SetValue(''Path'', $next, [Microsoft.Win32.RegistryValueKind]::ExpandString) } }; $k.Close() }"'
  SendMessage ${HWND_BROADCAST} ${WM_WININICHANGE} 0 "STR:Environment" /TIMEOUT=1000
!macroend
