Option Explicit

' Starts the LeanRecall daemon in the background and opens its web UI.
' Usage: wscript.exe leanrecall-launch.vbs [/silent]

Dim shell, fso, base, exePath, cfgPath, port, silent
Set shell = CreateObject("WScript.Shell")
Set fso = CreateObject("Scripting.FileSystemObject")

base = fso.GetParentFolderName(WScript.ScriptFullName)
exePath = fso.BuildPath(base, "leanrecalld.exe")
cfgPath = fso.BuildPath(base, "config.toml")
silent = False
If WScript.Arguments.Named.Exists("silent") Then silent = True

If Not fso.FileExists(exePath) Then
  MsgBox "leanrecalld.exe was not found in " & base, vbCritical, "LeanRecall"
  WScript.Quit 1
End If
If Not fso.FileExists(cfgPath) Then
  cfgPath = fso.BuildPath(base, "config.install.toml")
End If

port = ReadServerPort(cfgPath)

shell.CurrentDirectory = base
If fso.FileExists(cfgPath) Then
  shell.Run """" & exePath & """ --config """ & cfgPath & """", 0, False
Else
  shell.Run """" & exePath & """", 0, False
End If

If Not silent Then
  WScript.Sleep 1500
  shell.Run "http://127.0.0.1:" & port & "/", 1, False
End If

Function ReadServerPort(path)
  Dim result, inServer, ts, line, trimmed, pos, key, value
  result = 8083
  inServer = False
  If Not fso.FileExists(path) Then
    ReadServerPort = result
    Exit Function
  End If
  Set ts = fso.OpenTextFile(path, 1)
  Do Until ts.AtEndOfStream
    line = ts.ReadLine
    pos = InStr(line, "#")
    If pos > 0 Then line = Left(line, pos - 1)
    trimmed = Trim(line)
    If Left(trimmed, 1) = "[" And Right(trimmed, 1) = "]" Then
      inServer = (LCase(trimmed) = "[server]")
    ElseIf inServer Then
      pos = InStr(trimmed, "=")
      If pos > 0 Then
        key = LCase(Trim(Left(trimmed, pos - 1)))
        value = Trim(Mid(trimmed, pos + 1))
        If key = "port" Then
          If IsNumeric(value) Then result = CLng(value)
        End If
      End If
    End If
  Loop
  ts.Close
  If result < 1 Or result > 65535 Then result = 8083
  ReadServerPort = result
End Function
