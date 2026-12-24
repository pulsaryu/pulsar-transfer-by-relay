Option Explicit

Const PairId = "ec08bf36d346865a4a0fcd9a528a8689"
Const RelayUrl = "wss://120.24.151.19/v1/ws"
Const ReceiveDir = "D:\transfer\Received"
Const CaFile = "" ' Leave blank to use the built-in relay CA.
Const ReceiverExe = "pulsar-transfer.exe"
Const TrayExe = "pulsar-tray.exe"

Dim fs, scriptDir, stateDir, guardPath, ownsGuard, problem
Set fs = CreateObject("Scripting.FileSystemObject")
scriptDir = fs.GetParentFolderName(WScript.ScriptFullName)
ownsGuard = False

On Error Resume Next
Start
problem = Err.Description
If ownsGuard Then fs.DeleteFolder guardPath
On Error GoTo 0
If Len(problem) > 0 Then
    MsgBox problem, vbExclamation, "Start Pulsar"
    WScript.Quit 1
End If

Sub Start()
    Dim name, missing, environment, stateRoot, processes, sessionId
    Dim process, arguments, receiverRunning, receiverUnreadable, trayRunning, desktop
    Dim caPath, caArgument
    missing = ""
    For Each name In Array(ReceiverExe, TrayExe, "access-token", "pair-code.txt")
        If Not fs.FileExists(fs.BuildPath(scriptDir, name)) Then
            missing = missing & vbCrLf & "  " & name
        End If
    Next
    If Len(missing) > 0 Then
        Fail "Place the missing files beside Start-Pulsar.vbs." & vbCrLf & scriptDir & vbCrLf & missing
    End If
    caPath = ""
    caArgument = ""
    If Len(CaFile) > 0 Then
        caPath = CaFile
        If Len(fs.GetDriveName(caPath)) = 0 Then caPath = fs.BuildPath(scriptDir, caPath)
        caPath = fs.GetAbsolutePathName(caPath)
        If Not fs.FileExists(caPath) Then Fail "Could not find the configured CA file." & vbCrLf & caPath
        caArgument = " --ca-file " & Quoted(caPath)
    End If

    Set environment = CreateObject("WScript.Shell").Environment("PROCESS")
    If Len(environment("ProgramData")) = 0 Then Fail "The ProgramData path is unavailable."
    stateRoot = fs.BuildPath(environment("ProgramData"), "Pulsar")
    stateDir = fs.BuildPath(stateRoot, "state")
    EnsureFolder stateRoot
    EnsureFolder stateDir
    guardPath = fs.BuildPath(stateDir, ".manual-start-lock")
    ownsGuard = TakeGuard()
    If Not ownsGuard Then Exit Sub

    Set processes = GetObject("winmgmts:{impersonationLevel=impersonate}!\\.\root\cimv2").ExecQuery( _
        "SELECT Name, CommandLine, SessionId FROM Win32_Process WHERE Name='pulsar-transfer.exe' " & _
        "OR Name='pulsar-tray.exe' OR Name='" & fs.GetFileName(WScript.FullName) & "'")
    sessionId = LauncherSession(processes)
    receiverRunning = False
    receiverUnreadable = False
    trayRunning = False

    For Each process In processes
        Select Case LCase(process.Name)
            Case ReceiverExe
                If Len(process.CommandLine & "") = 0 Then
                    receiverUnreadable = True
                Else
                    Set arguments = ParseArguments(process.CommandLine)
                    If arguments.Count >= 3 Then
                        If ArgumentAt(arguments, 1) = "receive" Then
                            If MatchesReceiver(arguments, caPath) Then receiverRunning = True
                        End If
                    End If
                End If
            Case TrayExe
                If sessionId <> -1 And sessionId = ProcessSession(process) Then
                    If Len(process.CommandLine & "") = 0 Then
                        Fail "The current Pulsar tray settings could not be read. Exit the tray and retry."
                    End If
                    Set arguments = ParseArguments(process.CommandLine)
                    If Not SamePath(OptionValue(arguments, "--state-dir", stateDir), stateDir) Then
                        Fail "The current Pulsar tray reads a different status directory. Exit the tray and retry."
                    End If
                    trayRunning = True
                End If
        End Select
    Next

    If receiverUnreadable And Not receiverRunning Then
        ' An existing receiver may belong to another account.
        ' Let the tray interpret the shared snapshot without starting another receiver.
        If Not fs.FileExists(fs.BuildPath(stateDir, "status.json")) Then
            Fail "A Pulsar process is running with unreadable settings. Check it before launching another receiver."
        End If
        receiverRunning = True
    End If

    If Not receiverRunning Then
        If Not fs.FolderExists(fs.GetDriveName(ReceiveDir) & "\") Then
            Fail "The drive for the receiving folder is unavailable." & vbCrLf & ReceiveDir
        End If
    End If

    Set desktop = CreateObject("Shell.Application")
    If Not receiverRunning Then
        desktop.ShellExecute fs.BuildPath(scriptDir, ReceiverExe), _
            "receive " & PairId & " --relay " & Quoted(RelayUrl) & caArgument & _
            " --token-file " & Quoted(fs.BuildPath(scriptDir, "access-token")) & _
            " --code-file " & Quoted(fs.BuildPath(scriptDir, "pair-code.txt")) & _
            " --receive-dir " & Quoted(ReceiveDir) & " --state-dir " & Quoted(stateDir), _
            scriptDir, "open", 0
    End If
    If Not trayRunning Then
        desktop.ShellExecute fs.BuildPath(scriptDir, TrayExe), _
            "--state-dir " & Quoted(stateDir), scriptDir, "open", 0
    End If
End Sub

Sub EnsureFolder(path)
    If fs.FolderExists(path) Then Exit Sub
    On Error Resume Next
    fs.CreateFolder path
    On Error GoTo 0
    If Not fs.FolderExists(path) Then Fail "Could not create the status directory." & vbCrLf & path
End Sub

Function TakeGuard()
    Dim started, attempt, age
    TakeGuard = False
    For attempt = 1 To 2
        On Error Resume Next
        fs.CreateFolder guardPath
        started = (Err.Number = 0)
        On Error GoTo 0
        If started Then
            TakeGuard = True
            Exit Function
        End If
        If fs.FolderExists(guardPath) Then
            ' A normally exited launcher removes this empty directory.
            age = 0
            On Error Resume Next
            age = DateDiff("s", fs.GetFolder(guardPath).DateCreated, Now)
            On Error GoTo 0
            If age > 120 Then
                Fail "A previous launch left a lock. If no launcher is running, remove this empty folder and retry." & _
                    vbCrLf & guardPath
            End If
            Exit Function
        End If
    Next
    Fail "The current account could not write to the status directory." & vbCrLf & stateDir
End Function

Function LauncherSession(processes)
    Dim process, hostName, sessionId
    LauncherSession = -1
    hostName = fs.GetFileName(WScript.FullName)
    For Each process In processes
        If StrComp(process.Name, hostName, vbTextCompare) = 0 Then
            If Not IsNull(process.CommandLine) Then
                If InStr(1, process.CommandLine, WScript.ScriptFullName, vbTextCompare) > 0 Then
                    sessionId = ProcessSession(process)
                    If LauncherSession <> -1 And LauncherSession <> sessionId Then
                        LauncherSession = -1
                        Exit Function
                    End If
                    LauncherSession = sessionId
                End If
            End If
        End If
    Next
End Function

Function ProcessSession(process)
    Dim sessionId
    ProcessSession = -1
    ' If the session is unavailable, the native tray still checks its own desktop.
    On Error Resume Next
    sessionId = process.SessionId
    If Err.Number = 0 And Not IsNull(sessionId) Then ProcessSession = sessionId
    On Error GoTo 0
End Function

Function MatchesReceiver(arguments, caPath)
    Dim sameState, samePair, sameFolder, sameCa
    sameState = SamePath(OptionValue(arguments, "--state-dir", stateDir), stateDir)
    samePair = ArgumentAt(arguments, 2) = PairId And _
        OptionValue(arguments, "--relay", "") = RelayUrl
    sameFolder = SamePath(OptionValue(arguments, "--receive-dir", ""), ReceiveDir)
    sameCa = Len(caPath) = 0 Or SamePath(OptionValue(arguments, "--ca-file", ""), caPath)
    MatchesReceiver = sameState And samePair And sameFolder And sameCa
    If Not MatchesReceiver And (sameState Or samePair Or sameFolder) Then
        Fail "A receiver is already running with different settings for this pair, receiving folder or status directory." & _
            vbCrLf & "Use that receiver or stop it before launching this one."
    End If
End Function

Function ParseArguments(commandLine)
    Dim pattern, quote
    quote = Chr(34)
    Set pattern = New RegExp
    pattern.Global = True
    pattern.Pattern = "(" & quote & "[^" & quote & "]*" & quote & "|[^" & quote & " " & vbTab & "])+"
    Set ParseArguments = pattern.Execute(commandLine)
End Function

Function OptionValue(arguments, flag, fallback)
    Dim index, item, prefix
    OptionValue = fallback
    prefix = flag & "="
    For index = 1 To arguments.Count - 1
        item = ArgumentAt(arguments, index)
        If item = flag And index + 1 < arguments.Count Then
            OptionValue = ArgumentAt(arguments, index + 1)
            Exit Function
        End If
        If Left(item, Len(prefix)) = prefix Then
            OptionValue = Mid(item, Len(prefix) + 1)
            Exit Function
        End If
    Next
End Function

Function ArgumentAt(arguments, index)
    ArgumentAt = Replace(arguments.Item(index).Value, Chr(34), "")
End Function

Function SamePath(first, second)
    SamePath = False
    If Len(first) = 0 Or Len(second) = 0 Then Exit Function
    SamePath = StrComp(fs.GetAbsolutePathName(first), fs.GetAbsolutePathName(second), vbTextCompare) = 0
End Function

Function Quoted(value)
    Dim trailing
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
