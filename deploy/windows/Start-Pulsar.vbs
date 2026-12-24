Option Explicit

Const RelayUrl = "" ' Leave blank to use the built-in relay address.
Const CaFile = "" ' Leave blank to use the built-in relay CA.
Const TokenFile = "" ' Set a file path to override the built-in access token.
Const CodeFile = "" ' Optional share-code import, or a code file for a legacy PairId.
Const PairId = "" ' Leave blank for automatic pairing.
Const ReceiveDir = "" ' Defaults to LocalAppData\Pulsar\received.
Const StateDir = "" ' Defaults to LocalAppData\Pulsar\state.
Const ReceiverExe = "pulsar-transfer.exe"
Const TrayExe = "pulsar-tray.exe"

Dim fs, scriptDir, problem
Set fs = CreateObject("Scripting.FileSystemObject")
scriptDir = fs.GetParentFolderName(WScript.ScriptFullName)

On Error Resume Next
Start
problem = Err.Description
On Error GoTo 0
If Len(problem) > 0 Then
    MsgBox problem, vbExclamation, "Start Pulsar"
    WScript.Quit 1
End If

Sub Start()
    Dim name, missing, shell, environment, localData, root, state, inbox, args, desktop, pattern
    missing = ""
    For Each name In Array(ReceiverExe, TrayExe)
        If Not fs.FileExists(fs.BuildPath(scriptDir, name)) Then missing = missing & vbCrLf & "  " & name
    Next
    If Len(missing) > 0 Then Fail "Place the missing files beside Start-Pulsar.vbs." & missing

    Set shell = CreateObject("WScript.Shell")
    Set environment = shell.Environment("PROCESS")
    localData = environment("LOCALAPPDATA")
    If Len(localData) = 0 Then Fail "The LocalAppData path is unavailable."
    root = fs.BuildPath(localData, "Pulsar")
    state = fs.BuildPath(root, "state")
    inbox = fs.BuildPath(root, "received")
    If Len(StateDir) > 0 Then state = AbsolutePath(StateDir)
    If Len(ReceiveDir) > 0 Then inbox = AbsolutePath(ReceiveDir)

    args = "receive"
    If Len(PairId) > 0 Then
        Set pattern = New RegExp
        pattern.Pattern = "^[0-9a-f]{32}$"
        If Not pattern.Test(PairId) Then Fail "PairId must be a legacy pair ID. Use CodeFile for a share code."
        args = args & " " & PairId
    Else
        args = args & " --auto-pair"
    End If
    If Len(RelayUrl) > 0 Then args = args & " --relay " & Quoted(RelayUrl)
    If Len(CaFile) > 0 Then args = args & " --ca-file " & ConfiguredFile(CaFile, "CA file")
    If Len(TokenFile) > 0 Then args = args & " --token-file " & ConfiguredFile(TokenFile, "access token file")
    If Len(CodeFile) > 0 Then
        args = args & " --code-file " & ConfiguredFile(CodeFile, "pairing code file")
    ElseIf Len(PairId) > 0 Then
        args = args & " --code-file " & ConfiguredFile("pair-code.txt", "pairing code file")
    End If
    args = args & " --receive-dir " & Quoted(inbox) & " --state-dir " & Quoted(state)

    Set desktop = CreateObject("Shell.Application")
    ' The receiver locks its state directory and the tray has a per-session instance lock.
    desktop.ShellExecute fs.BuildPath(scriptDir, ReceiverExe), args, scriptDir, "open", 0
    desktop.ShellExecute fs.BuildPath(scriptDir, TrayExe), "--state-dir " & Quoted(state), scriptDir, "open", 0
End Sub

Function AbsolutePath(value)
    If Len(fs.GetDriveName(value)) = 0 Then value = fs.BuildPath(scriptDir, value)
    AbsolutePath = fs.GetAbsolutePathName(value)
End Function

Function ConfiguredFile(value, label)
    Dim path
    path = AbsolutePath(value)
    If Not fs.FileExists(path) Then Fail "Could not read the configured " & label & "."
    ConfiguredFile = Quoted(path)
End Function

Function Quoted(value)
    Dim trailing
    If InStr(value, Chr(34)) > 0 Then Fail "A launch setting contains an unsupported quotation mark."
    trailing = Len(value)
    Do While trailing > 0
        If Mid(value, trailing, 1) <> "\" Then Exit Do
        trailing = trailing - 1
    Loop
    Quoted = Chr(34) & value & String(Len(value) - trailing, "\") & Chr(34)
End Function

Sub Fail(message)
    Err.Raise vbObjectError + 1, "Start Pulsar", message
End Sub
