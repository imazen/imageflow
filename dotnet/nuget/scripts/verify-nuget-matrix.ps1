#!/usr/bin/env pwsh
<#
.SYNOPSIS
Cross-environment verification matrix for Imageflow NuGet packages on Windows.

.DESCRIPTION
Tests real packed Imageflow NuGet packages from -FeedDir across:
- Package layout & .targets inspection (NativeRuntime + NativeTool)
- .NET 8 (and .NET 10 if installed) Console & ASP.NET Core (FDD, win-x64 SC, linux-x64 cross-publish)
- SDK-style net462 / net472 / net48 Console EXEs (direct Imageflow.Net.All & transitive wrapper)
- SDK-style net472 Class Library (64-bit & 32-bit AppDomain hosts + dotnet pack leak check)
- Legacy ToolsVersion="15.0" PackageReference Console & ASP.NET Web Application (MSBuild, _CopyWebApplication, WebPublish, WebDeploy ZIP, IIS 64/32, Incremental/Clean)
- Legacy ToolsVersion="12.0" packages.config Console & ASP.NET Web Application (nuget.exe + MSBuild + ProjectReference)
- Opt-out properties (ImageflowCopyNativeAssets, ImageflowCopyNativeWinX86)
- Imageflow.NativeTool.win-* in SDK EXE & legacy WebApp (copies imageflow_tool.exe cleanly without site-root pollution)
#>
[CmdletBinding()]
param(
    [Parameter(Mandatory = $true)]
    [string]$FeedDir,

    [Parameter(Mandatory = $true)]
    [string]$PackageVersion,

    [Parameter(Mandatory = $false)]
    [string]$WorkDir = "",

    [Parameter(Mandatory = $false)]
    [string]$ImageflowNetVersion = "0.15.2"
)

$ErrorActionPreference = "Stop"
Set-StrictMode -Version Latest

if (-not (Test-Path $FeedDir)) {
    throw "FeedDir not found: $FeedDir"
}
$FeedDir = (Resolve-Path $FeedDir).Path

if ([string]::IsNullOrWhiteSpace($WorkDir)) {
    $WorkDir = Join-Path ([System.IO.Path]::GetTempPath()) ("imageflow-nuget-matrix-" + [Guid]::NewGuid().ToString("N").Substring(0, 8))
}
if (Test-Path $WorkDir) {
    Remove-Item -Recurse -Force $WorkDir
}
New-Item -ItemType Directory -Force -Path $WorkDir | Out-Null
$WorkDir = (Resolve-Path $WorkDir).Path

# ==============================================================================
# Locate Visual Studio MSBuild, WebApplication.targets, and nuget.exe
# ==============================================================================
$vswhere = Join-Path ${env:ProgramFiles(x86)} "Microsoft Visual Studio\Installer\vswhere.exe"
if (-not (Test-Path $vswhere)) {
    throw "vswhere.exe not found at $vswhere"
}
$vsPath = (& $vswhere -latest -products * -requires Microsoft.Component.MSBuild -property installationPath | Select-Object -First 1)
$vsVerRaw = (& $vswhere -latest -products * -requires Microsoft.Component.MSBuild -property installationVersion | Select-Object -First 1)
if ([string]::IsNullOrWhiteSpace($vsPath)) {
    throw "Could not locate Visual Studio with MSBuild via vswhere"
}
$vsMajor = ($vsVerRaw -split '\.')[0] + ".0"
$msbuild = Join-Path $vsPath "MSBuild\Current\Bin\MSBuild.exe"
if (-not (Test-Path $msbuild)) {
    throw "MSBuild.exe not found at $msbuild"
}

$vsWebTargets = $null
foreach ($vCand in @($vsMajor, "17.0", "18.0", "16.0")) {
    $candPath = Join-Path $vsPath "MSBuild\Microsoft\VisualStudio\v$vCand\WebApplications\Microsoft.WebApplication.targets"
    if (Test-Path $candPath) {
        $vsWebTargets = $candPath
        $vsMajor = $vCand
        break
    }
}
if (-not $vsWebTargets) {
    throw "Microsoft.WebApplication.targets not found under $vsPath"
}

$nugetCmd = Get-Command nuget.exe -ErrorAction SilentlyContinue
if ($nugetCmd) {
    $nugetExe = $nugetCmd.Source
} else {
    $toolsDir = Join-Path $WorkDir "tools"
    New-Item -ItemType Directory -Force -Path $toolsDir | Out-Null
    $nugetExe = Join-Path $toolsDir "nuget.exe"
    Write-Host "Downloading nuget.exe to $nugetExe ..."
    Invoke-WebRequest -Uri "https://dist.nuget.org/win-x86-commandline/latest/nuget.exe" -OutFile $nugetExe
}

# Detect installed modern .NET TFMs (test net8.0 and net10.0 when available)
$sdkLines = & dotnet --list-sdks
$modernTfms = [System.Collections.Generic.List[string]]::new()
if ($sdkLines -match '^8\.') { $modernTfms.Add("net8.0") }
if ($sdkLines -match '^10\.') { $modernTfms.Add("net10.0") }
if ($modernTfms.Count -eq 0) {
    if ($sdkLines -match '^9\.') { $modernTfms.Add("net9.0") }
    else { throw "No supported modern .NET SDK (8/9/10) found: $($sdkLines -join ', ')" }
}

Write-Host "=== Imageflow Cross-Environment NuGet Verification Matrix ===" -ForegroundColor Cyan
Write-Host "  FeedDir:         $FeedDir"
Write-Host "  PackageVersion:  $PackageVersion"
Write-Host "  WorkDir:         $WorkDir"
Write-Host "  MSBuild:         $msbuild (VisualStudioVersion=$vsMajor)"
Write-Host "  WebTargets:      $vsWebTargets"
Write-Host "  NuGet.exe:       $nugetExe"
Write-Host "  Modern TFMs:     $($modernTfms -join ', ')"

$cache = Join-Path $WorkDir "nuget-cache"
$wrapperFeed = Join-Path $WorkDir "wrapper-feed"
New-Item -ItemType Directory -Force -Path $cache, $wrapperFeed | Out-Null

$nugetConfigXml = @"
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <packageSources>
    <clear />
    <add key="local-imageflow" value="$FeedDir" />
    <add key="local-wrapper" value="$wrapperFeed" />
    <add key="nuget.org" value="https://api.nuget.org/v3/index.json" />
  </packageSources>
  <config>
    <add key="globalPackagesFolder" value="$cache" />
  </config>
</configuration>
"@
$nugetConfigPath = Join-Path $WorkDir "nuget.config"
Set-Content -Path $nugetConfigPath -Value $nugetConfigXml -Encoding UTF8
$env:NUGET_PACKAGES = $cache

Add-Type -AssemblyName System.IO.Compression.FileSystem
$results = [System.Collections.Generic.List[object]]::new()

function Add-Result($id, $name, $passed, $details) {
    $status = if ($passed) { "PASS" } else { "FAIL" }
    Write-Host "[$status] $id - $name :: $details" -ForegroundColor $(if ($passed) { "Green" } else { "Red" })
    $results.Add([PSCustomObject]@{ Cell = $id; Scenario = $name; Status = $status; Details = $details })
}

function Get-NativeFiles($dir) {
    if (-not (Test-Path $dir)) { return , [string[]]@() }
    [string[]]$items = @(Get-ChildItem $dir -Recurse -File | Where-Object { $_.Name -match "^(lib)?imageflow\.(dll|so|dylib)$" } | ForEach-Object {
        $_.FullName.Substring($dir.Length + 1).Replace('\', '/')
    } | Sort-Object)
    return , $items
}

function Get-ToolFiles($dir) {
    if (-not (Test-Path $dir)) { return , [string[]]@() }
    [string[]]$items = @(Get-ChildItem $dir -Recurse -File | Where-Object { $_.Name -match "^imageflow_tool(\.exe)?$" } | ForEach-Object {
        $_.FullName.Substring($dir.Length + 1).Replace('\', '/')
    } | Sort-Object)
    return , $items
}

function Test-NupkgStructure {
    param(
        [string]$PkgId,
        [string]$Rid,
        [string]$ExpectedBinary,
        [bool]$ExpectWindowsTargets
    )
    $pkgFile = Join-Path $FeedDir "$PkgId.$PackageVersion.nupkg"
    if (-not (Test-Path $pkgFile)) {
        Add-Result "PKG-$PkgId" "Package layout ($PkgId)" $false "Missing $pkgFile"
        return
    }
    $zip = [System.IO.Compression.ZipFile]::OpenRead($pkgFile)
    try {
        $entries = @($zip.Entries | Select-Object -ExpandProperty FullName)
        $binEntry = $zip.Entries | Where-Object { $_.FullName -eq "runtimes/$Rid/native/$ExpectedBinary" } | Select-Object -First 1
        $binOk = ($null -ne $binEntry) -and ($binEntry.Length -gt 0)
        $hasNetStd = $entries -contains "lib/netstandard2.0/_._"
        $hasNet45 = $entries -contains "lib/net45/_._"
        $hasBuild = $entries -contains "build/net45/$PkgId.targets"
        $hasTrans = $entries -contains "buildTransitive/net45/$PkgId.targets"
        $anyTargets = @($entries | Where-Object { $_ -match "^(build|buildTransitive)/" }).Count -gt 0

        $targetsContentOk = $true
        if ($ExpectWindowsTargets -and $hasBuild -and $hasTrans) {
            foreach ($tPath in @("build/net45/$PkgId.targets", "buildTransitive/net45/$PkgId.targets")) {
                $e = $zip.GetEntry($tPath)
                $sr = [System.IO.StreamReader]::new($e.Open())
                $txt = $sr.ReadToEnd()
                $sr.Dispose()
                if ($txt -match "<Content\b" -or $txt -notmatch "<None\b" -or $txt -notmatch "_UsingDefaultRuntimeIdentifier" -or $txt -notmatch "_UsingDefaultPlatformTarget") {
                    $targetsContentOk = $false
                }
            }
        }

        if ($ExpectWindowsTargets) {
            $ok = $binOk -and $hasNetStd -and $hasNet45 -and $hasBuild -and $hasTrans -and $targetsContentOk
            Add-Result "PKG-$PkgId" "Package layout & targets ($PkgId)" $ok "binSize=$($binEntry.Length) net45=$hasNet45 build=$hasBuild buildTransitive=$hasTrans targetsValid=$targetsContentOk"
        } else {
            $ok = $binOk -and $hasNetStd -and (-not $anyTargets)
            Add-Result "PKG-$PkgId" "Package layout ($PkgId)" $ok "binSize=$($binEntry.Length) noBuildTargets=$(-not $anyTargets)"
        }
    } finally {
        $zip.Dispose()
    }
}

# ==============================================================================
# STEP 0: Verify .nupkg package layouts & targets content
# ==============================================================================
Write-Host "`n=== STEP 0: Verify .nupkg Structure ===" -ForegroundColor Cyan
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.win-x86_64" -Rid "win-x64"   -ExpectedBinary "imageflow.dll"       -ExpectWindowsTargets $true
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.win-x86"    -Rid "win-x86"   -ExpectedBinary "imageflow.dll"       -ExpectWindowsTargets $true
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.win-arm64"  -Rid "win-arm64" -ExpectedBinary "imageflow.dll"       -ExpectWindowsTargets $true
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.linux-x64"  -Rid "linux-x64" -ExpectedBinary "libimageflow.so"     -ExpectWindowsTargets $false
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.linux-arm64"-Rid "linux-arm64"-ExpectedBinary "libimageflow.so"    -ExpectWindowsTargets $false
Test-NupkgStructure -PkgId "Imageflow.NativeRuntime.osx-arm64"  -Rid "osx-arm64" -ExpectedBinary "libimageflow.dylib"  -ExpectWindowsTargets $false
Test-NupkgStructure -PkgId "Imageflow.NativeTool.win-x86_64"    -Rid "win-x64"   -ExpectedBinary "imageflow_tool.exe"  -ExpectWindowsTargets $true
Test-NupkgStructure -PkgId "Imageflow.NativeTool.win-x86"       -Rid "win-x86"   -ExpectedBinary "imageflow_tool.exe"  -ExpectWindowsTargets $true
Test-NupkgStructure -PkgId "Imageflow.NativeTool.win-arm64"     -Rid "win-arm64" -ExpectedBinary "imageflow_tool.exe"  -ExpectWindowsTargets $true

# ==============================================================================
# Build Transitive Wrapper Package (simulates ImageResizer.Plugins.Imageflow)
# ==============================================================================
Write-Host "`n=== Packing Transitive Wrapper Package (TestWrapper.Imageflow) ===" -ForegroundColor Cyan
$wrapDir = Join-Path $WorkDir "TestWrapper"
New-Item -ItemType Directory -Force -Path $wrapDir | Out-Null
Set-Content "$wrapDir\Wrapper.cs" "namespace TestWrapper { public static class Marker { public static string Name => `"TestWrapper`"; } }" -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net472</TargetFramework>
    <PackageId>TestWrapper.Imageflow</PackageId>
    <Version>1.0.0</Version>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net" Version="$ImageflowNetVersion" />
    <PackageReference Include="Imageflow.NativeRuntime.win-x86_64" Version="$PackageVersion" />
    <PackageReference Include="Imageflow.NativeRuntime.win-x86" Version="$PackageVersion" />
  </ItemGroup>
</Project>
"@ | Set-Content "$wrapDir\TestWrapper.Imageflow.csproj" -Encoding UTF8
& dotnet pack "$wrapDir\TestWrapper.Imageflow.csproj" -c Release -o $wrapperFeed --nologo -v:q
if ($LASTEXITCODE -ne 0) { throw "Failed to pack TestWrapper.Imageflow" }

# Standard Web.config with binding redirects for Imageflow.Net on net472
$webConfigXml = @'
<?xml version="1.0" encoding="utf-8"?>
<configuration>
  <system.web>
    <compilation targetFramework="4.7.2" />
  </system.web>
  <runtime>
    <assemblyBinding xmlns="urn:schemas-microsoft-com:asm.v1">
      <dependentAssembly>
        <assemblyIdentity name="System.Runtime.CompilerServices.Unsafe" publicKeyToken="b03f5f7f11d50a3a" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-6.0.3.0" newVersion="6.0.3.0" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="System.Memory" publicKeyToken="cc7b13ffcd2ddd51" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-4.0.5.0" newVersion="4.0.5.0" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="System.Buffers" publicKeyToken="cc7b13ffcd2ddd51" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-4.0.5.0" newVersion="4.0.5.0" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="System.Numerics.Vectors" publicKeyToken="b03f5f7f11d50a3a" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-4.1.6.0" newVersion="4.1.6.0" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="System.Threading.Tasks.Extensions" publicKeyToken="cc7b13ffcd2ddd51" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-4.2.0.1" newVersion="4.2.0.1" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="Microsoft.Bcl.AsyncInterfaces" publicKeyToken="cc7b13ffcd2ddd51" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-8.0.0.0" newVersion="8.0.0.0" />
      </dependentAssembly>
      <dependentAssembly>
        <assemblyIdentity name="System.Text.Json" publicKeyToken="cc7b13ffcd2ddd51" culture="neutral" />
        <bindingRedirect oldVersion="0.0.0.0-8.0.0.6" newVersion="8.0.0.6" />
      </dependentAssembly>
    </assemblyBinding>
  </runtime>
</configuration>
'@

$sharedRunCode = @'
using System;
using System.Diagnostics;
using System.Linq;
using System.Runtime.InteropServices;
using Imageflow.Fluent;

public static class ImageflowProbe
{
    private static readonly byte[] TinyPng = Convert.FromBase64String(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==");

    public static string Run()
    {
        var info = ImageJob.GetImageInfoAsync(
            MemorySource.Borrow(TinyPng, MemoryLifetimePromise.MemoryValidUntilAfterJobDisposed),
            SourceLifetime.TransferOwnership).GetAwaiter().GetResult();

        using (var job = new ImageJob())
        {
            var res = job.BuildCommandString(
                MemorySource.Borrow(TinyPng, MemoryLifetimePromise.MemoryValidUntilAfterJobDisposed),
                new BytesDestination(),
                "width=4&height=4&scale=both&format=png").Finish().InProcessAsync().GetAwaiter().GetResult();
            var outBytes = res.First.TryGetBytes();
            if (!outBytes.HasValue || outBytes.Value.Count == 0)
                throw new Exception("BuildCommandString returned empty bytes");
            if (res.First.Width != 4 || res.First.Height != 4)
                throw new Exception($"Unexpected resized dims: {res.First.Width}x{res.First.Height}");
        }

        string loaded = "(not-enumerated)";
        try
        {
            var mod = Process.GetCurrentProcess().Modules.Cast<ProcessModule>()
                .FirstOrDefault(m => m.ModuleName.Equals("imageflow.dll", StringComparison.OrdinalIgnoreCase));
            loaded = mod?.FileName ?? "(not-found)";
        }
        catch { }

        return $"OK|64bit={Environment.Is64BitProcess}|Arch={RuntimeInformation.ProcessArchitecture}|Info={info.ImageWidth}x{info.ImageHeight}|Loaded={loaded}";
    }
}
'@

$consoleMain = @'
using System;
class Program
{
    static int Main()
    {
        try
        {
            Console.WriteLine(ImageflowProbe.Run());
            return 0;
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(ex.ToString());
            return 1;
        }
    }
}
'@

# ==============================================================================
# Build Host64.exe & Host32.exe (net472 AppDomain harnesses for ClassLib & IIS)
# ==============================================================================
Write-Host "`n=== Building Host64 & Host32 AppDomain Harnesses ===" -ForegroundColor Cyan
$harnessCs = @'
using System;
using System.IO;
using System.Reflection;

public class ProbeRunner : MarshalByRefObject
{
    public string Execute(string assemblyPath, string typeName, string methodName)
    {
        var asm = Assembly.LoadFrom(assemblyPath);
        var type = asm.GetType(typeName, throwOnError: true);
        var method = type.GetMethod(methodName, BindingFlags.Public | BindingFlags.Static);
        return (string)method.Invoke(null, null);
    }
}

class HostProgram
{
    static int Main(string[] args)
    {
        try
        {
            string appBase = Path.GetFullPath(args[0]);
            string privateBin = args[1] == "-" ? null : args[1];
            string asmPath = Path.IsPathRooted(args[2]) ? args[2] : Path.Combine(appBase, args[2]);
            string typeName = args[3];
            string methodName = args[4];

            var setup = new AppDomainSetup
            {
                ApplicationBase = appBase,
                PrivateBinPath = privateBin,
                ConfigurationFile = File.Exists(Path.Combine(appBase, "Web.config"))
                    ? Path.Combine(appBase, "Web.config")
                    : (File.Exists(asmPath + ".config") ? asmPath + ".config" : null)
            };
            var domain = AppDomain.CreateDomain("ProbeDomain", null, setup);
            try
            {
                var runner = (ProbeRunner)domain.CreateInstanceFromAndUnwrap(
                    typeof(ProbeRunner).Assembly.Location, typeof(ProbeRunner).FullName);
                var result = runner.Execute(asmPath, typeName, methodName);
                Console.WriteLine($"HOST_OK|AppBase={appBase}|RelSearch={privateBin ?? ""}|{result}");
                return 0;
            }
            finally
            {
                AppDomain.Unload(domain);
            }
        }
        catch (Exception ex)
        {
            Console.Error.WriteLine(ex.ToString());
            return 1;
        }
    }
}
'@

foreach ($arch in @("x64", "x86")) {
    $hDir = Join-Path $WorkDir "harness_$arch"
    New-Item -ItemType Directory -Force -Path $hDir | Out-Null
    Set-Content "$hDir\Host.cs" $harnessCs -Encoding UTF8
    @"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net472</TargetFramework>
    <PlatformTarget>$arch</PlatformTarget>
    <AssemblyName>Host_$arch</AssemblyName>
  </PropertyGroup>
</Project>
"@ | Set-Content "$hDir\Host_$arch.csproj" -Encoding UTF8
    & dotnet build "$hDir\Host_$arch.csproj" -c Release -o "$hDir\out" --nologo -v:q
    if ($LASTEXITCODE -ne 0) { throw "Failed to build Host_$arch" }
}
$host64 = "$WorkDir\harness_x64\out\Host_x64.exe"
$host32 = "$WorkDir\harness_x86\out\Host_x86.exe"

# ==============================================================================
# GROUP A: Modern .NET (net8.0 / net10.0) Console + ASP.NET Core via Imageflow.Net.All
# ==============================================================================
Write-Host "`n=== GROUP A: Modern .NET (Console + ASP.NET Core) ===" -ForegroundColor Cyan
foreach ($sdkInfo in @(
    @{ Kind = "Console"; Sdk = "Microsoft.NET.Sdk" },
    @{ Kind = "AspNetCore"; Sdk = "Microsoft.NET.Sdk.Web" }
)) {
    foreach ($tfm in $modernTfms) {
        $pDir = Join-Path $WorkDir "A_$($sdkInfo.Kind)_$tfm"
        New-Item -ItemType Directory -Force -Path $pDir | Out-Null
        Set-Content "$pDir\Probe.cs" $sharedRunCode -Encoding UTF8
        Set-Content "$pDir\Program.cs" $consoleMain -Encoding UTF8
        @"
<Project Sdk="$($sdkInfo.Sdk)">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>$tfm</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
  </ItemGroup>
</Project>
"@ | Set-Content "$pDir\App.csproj" -Encoding UTF8

        $pubFdd = "$pDir\pub_fdd"
        $null = & dotnet build "$pDir\App.csproj" -c Release --nologo 2>&1
        $bOk = ($LASTEXITCODE -eq 0)
        $rOut = & dotnet run --project "$pDir\App.csproj" -c Release --no-build 2>&1 | Out-String
        $rOk = ($LASTEXITCODE -eq 0) -and ($rOut -match "OK\|64bit=True")
        $null = & dotnet publish "$pDir\App.csproj" -c Release -o $pubFdd --nologo 2>&1
        $pOk = ($LASTEXITCODE -eq 0)
        $fddFiles = Get-NativeFiles $pubFdd
        $fddRunOut = & dotnet "$pubFdd\App.dll" 2>&1 | Out-String
        $fddRunOk = ($LASTEXITCODE -eq 0) -and ($fddRunOut -match "OK\|64bit=True")
        $hasWin64 = $fddFiles -contains "runtimes/win-x64/native/imageflow.dll"
        $hasLin64 = $fddFiles -contains "runtimes/linux-x64/native/libimageflow.so"
        $ok1 = $bOk -and $rOk -and $pOk -and $fddRunOk -and $hasWin64 -and $hasLin64
        Add-Result "A1-$($sdkInfo.Kind)-$tfm" "$tfm $($sdkInfo.Kind) FDD default" $ok1 "run=$($rOut.Trim()) | files=$($fddFiles.Count)"

        $pubWin = "$pDir\pub_winx64"
        $null = & dotnet publish "$pDir\App.csproj" -c Release -r win-x64 --self-contained true -o $pubWin --nologo 2>&1
        $pOk2 = ($LASTEXITCODE -eq 0)
        $winFiles = Get-NativeFiles $pubWin
        $winRunOut = & "$pubWin\App.exe" 2>&1 | Out-String
        $winRunOk = ($LASTEXITCODE -eq 0) -and ($winRunOut -match "OK\|64bit=True")
        $noX86 = -not ($winFiles -match "win-x86")
        $noLin = -not ($winFiles -match "linux")
        $ok2 = $pOk2 -and $winRunOk -and $noX86 -and $noLin -and ($winFiles -contains "imageflow.dll")
        Add-Result "A2-$($sdkInfo.Kind)-$tfm" "$tfm $($sdkInfo.Kind) -r win-x64 --self-contained" $ok2 "run=$($winRunOut.Trim()) | files=$($winFiles -join ',')"

        $pubLin = "$pDir\pub_linux64"
        $null = & dotnet publish "$pDir\App.csproj" -c Release -r linux-x64 --self-contained false -o $pubLin --nologo 2>&1
        $pOk3 = ($LASTEXITCODE -eq 0)
        $linFiles = Get-NativeFiles $pubLin
        $hasSo = $linFiles -contains "libimageflow.so"
        $noWinDll = -not ($linFiles -match "imageflow\.dll")
        $ok3 = $pOk3 -and $hasSo -and $noWinDll
        Add-Result "A3-$($sdkInfo.Kind)-$tfm" "$tfm $($sdkInfo.Kind) cross-publish -r linux-x64" $ok3 "files=$($linFiles -join ',')"
    }
}

# ==============================================================================
# GROUP B: SDK-style net472 Console EXE (Direct Imageflow.Net.All & Transitive Wrapper)
# ==============================================================================
Write-Host "`n=== GROUP B: SDK-style net472 Console EXE ===" -ForegroundColor Cyan
$bModes = @(
    @{ Mode = "Transitive"; PkgXml = "<PackageReference Include=`"TestWrapper.Imageflow`" Version=`"1.0.0`" />" },
    @{ Mode = "Direct";     PkgXml = "<PackageReference Include=`"Imageflow.Net.All`" Version=`"$PackageVersion`" />" }
)
$bCases = @(
    @{ Id = "B4";  Name = "Default (no RID, no PlatformTarget)"; ExtraProps = "";                                                          Expect64 = $true;  ForbidX86 = $false; ForbidX64 = $false },
    @{ Id = "B5";  Name = "Prefer32Bit=false";                   ExtraProps = "<Prefer32Bit>false</Prefer32Bit>";                          Expect64 = $true;  ForbidX86 = $false; ForbidX64 = $false },
    @{ Id = "B6";  Name = "PlatformTarget=x64 (no RID)";         ExtraProps = "<PlatformTarget>x64</PlatformTarget>";                      Expect64 = $true;  ForbidX86 = $true;  ForbidX64 = $false },
    @{ Id = "B7";  Name = "PlatformTarget=x86 (no RID)";         ExtraProps = "<PlatformTarget>x86</PlatformTarget>";                      Expect64 = $false; ForbidX86 = $false; ForbidX64 = $true  },
    @{ Id = "B8";  Name = "Explicit RID=win-x64";                ExtraProps = "<RuntimeIdentifier>win-x64</RuntimeIdentifier>";            Expect64 = $true;  ForbidX86 = $true;  ForbidX64 = $false },
    @{ Id = "B9";  Name = "Explicit RID=win-x86";                ExtraProps = "<RuntimeIdentifier>win-x86</RuntimeIdentifier>";            Expect64 = $false; ForbidX86 = $false; ForbidX64 = $true  },
    @{ Id = "B9b"; Name = "AnyCPU + Prefer32Bit=true";           ExtraProps = "<PlatformTarget>AnyCPU</PlatformTarget><Prefer32Bit>true</Prefer32Bit>"; Expect64 = $false; ForbidX86 = $false; ForbidX64 = $false },
    @{ Id = "B9c"; Name = "UseRidGraph=true";                    ExtraProps = "<UseRidGraph>true</UseRidGraph><Prefer32Bit>false</Prefer32Bit>";        Expect64 = $true;  ForbidX86 = $false; ForbidX64 = $false }
)

foreach ($m in $bModes) {
    foreach ($c in $bCases) {
        $pDir = Join-Path $WorkDir "$($c.Id)_$($m.Mode)"
        New-Item -ItemType Directory -Force -Path $pDir | Out-Null
        Set-Content "$pDir\Probe.cs" $sharedRunCode -Encoding UTF8
        Set-Content "$pDir\Program.cs" $consoleMain -Encoding UTF8
        @"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net472</TargetFramework>
    $($c.ExtraProps)
  </PropertyGroup>
  <ItemGroup>
    $($m.PkgXml)
  </ItemGroup>
</Project>
"@ | Set-Content "$pDir\App.csproj" -Encoding UTF8

        $outDir = "$pDir\out"
        $pubDir = "$pDir\pub"
        $bOut = & dotnet build "$pDir\App.csproj" -c Release -o $outDir --nologo 2>&1 | Out-String
        $bOk = ($LASTEXITCODE -eq 0) -and ($bOut -notmatch "MSB3021|MSB3270")
        $null = & dotnet publish "$pDir\App.csproj" -c Release -o $pubDir --nologo 2>&1 | Out-String
        $pOk = ($LASTEXITCODE -eq 0)

        $outFiles = Get-NativeFiles $outDir
        $pubFiles = Get-NativeFiles $pubDir

        $runOut = & "$outDir\App.exe" 2>&1 | Out-String
        $runOk = ($LASTEXITCODE -eq 0) -and ($runOut -match "OK\|64bit=$($c.Expect64)")
        $pubRunOut = & "$pubDir\App.exe" 2>&1 | Out-String
        $pubRunOk = ($LASTEXITCODE -eq 0) -and ($pubRunOut -match "OK\|64bit=$($c.Expect64)")

        $cleanX86 = (-not $c.ForbidX86) -or (-not ($outFiles -match "win-x86") -and -not ($pubFiles -match "win-x86"))
        $cleanX64 = (-not $c.ForbidX64) -or (-not ($outFiles -match "win-x64") -and -not ($pubFiles -match "win-x64"))
        $noLin = -not ($outFiles -match "linux") -and -not ($pubFiles -match "linux")

        $ok = $bOk -and $pOk -and $runOk -and $pubRunOk -and $cleanX86 -and $cleanX64 -and $noLin
        Add-Result "$($c.Id)-$($m.Mode)" "SDK net472 $($c.Name) ($($m.Mode))" $ok "buildRun=$($runOut.Trim()) | pubOk=$pubRunOk | outFiles=$($outFiles -join ',')"
    }
}

# ==============================================================================
# GROUP C: SDK-style net472 Class Library (64-bit & 32-bit host + dotnet pack)
# ==============================================================================
Write-Host "`n=== GROUP C: SDK-style net472 Class Library ===" -ForegroundColor Cyan
$cDir = Join-Path $WorkDir "C_ClassLib"
New-Item -ItemType Directory -Force -Path $cDir | Out-Null
Set-Content "$cDir\Probe.cs" $sharedRunCode -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net472</TargetFramework>
    <PackageId>TestConsumerLib</PackageId>
    <Version>1.0.0</Version>
    <AutoGenerateBindingRedirects>true</AutoGenerateBindingRedirects>
    <GenerateBindingRedirectsOutputType>true</GenerateBindingRedirectsOutputType>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
  </ItemGroup>
</Project>
"@ | Set-Content "$cDir\Lib.csproj" -Encoding UTF8

$cOut = "$cDir\out"
$null = & dotnet build "$cDir\Lib.csproj" -c Release -o $cOut --nologo 2>&1 | Out-String
$bOk = ($LASTEXITCODE -eq 0)
$cFiles = Get-NativeFiles $cOut
$r64 = & $host64 $cOut "-" "$cOut\Lib.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$ok64 = ($LASTEXITCODE -eq 0) -and ($r64 -match "OK\|64bit=True")
$r32 = & $host32 $cOut "-" "$cOut\Lib.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$ok32 = ($LASTEXITCODE -eq 0) -and ($r32 -match "OK\|64bit=False")

& dotnet pack "$cDir\Lib.csproj" -c Release -o "$cDir\pkg" --nologo -v:q | Out-Null
$zip = [System.IO.Compression.ZipFile]::OpenRead("$cDir\pkg\TestConsumerLib.1.0.0.nupkg")
$leakedDlls = @($zip.Entries | Where-Object { $_.FullName -match "(^|/)imageflow\.dll$" } | Select-Object -ExpandProperty FullName)
$zip.Dispose()
$packClean = ($leakedDlls.Count -eq 0)
Add-Result "C-ClassLib" "SDK net472 ClassLib (64/32 host + clean pack)" ($bOk -and $ok64 -and $ok32 -and $packClean) "files=$($cFiles -join ',') | packClean=$packClean"

# ==============================================================================
# GROUP D: Legacy non-SDK ToolsVersion="15.0" PackageReference (Console & WebApp)
# ==============================================================================
Write-Host "`n=== GROUP D: Legacy non-SDK ToolsVersion=15.0 PackageReference ===" -ForegroundColor Cyan
$d10Cases = @(
    @{ Sub = "AnyCPU_Pref32True";  PT = "AnyCPU"; P32 = "true";  Rid = "";        Expect64 = $false; ForbidX86 = $false; ForbidX64 = $false },
    @{ Sub = "AnyCPU_Pref32False"; PT = "AnyCPU"; P32 = "false"; Rid = "";        Expect64 = $true;  ForbidX86 = $false; ForbidX64 = $false },
    @{ Sub = "x64";                PT = "x64";    P32 = "false"; Rid = "";        Expect64 = $true;  ForbidX86 = $true;  ForbidX64 = $false },
    @{ Sub = "x86";                PT = "x86";    P32 = "false"; Rid = "";        Expect64 = $false; ForbidX86 = $false; ForbidX64 = $true  },
    @{ Sub = "ExplicitRid_x64";    PT = "x64";    P32 = "false"; Rid = "win-x64"; Expect64 = $true;  ForbidX86 = $true;  ForbidX64 = $false }
)
foreach ($dc in $d10Cases) {
    $pDir = Join-Path $WorkDir "D10_$($dc.Sub)"
    New-Item -ItemType Directory -Force -Path $pDir | Out-Null
    Set-Content "$pDir\Probe.cs" $sharedRunCode -Encoding UTF8
    Set-Content "$pDir\Program.cs" $consoleMain -Encoding UTF8
    $ridElem = if ($dc.Rid) { "<RuntimeIdentifier>$($dc.Rid)</RuntimeIdentifier>" } else { "" }
    @"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="15.0" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{11111111-1111-1111-1111-111111111111}</ProjectGuid>
    <OutputType>Exe</OutputType>
    <RootNamespace>LegacyConsolePR</RootNamespace>
    <AssemblyName>LegacyConsolePR</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
    <AutoGenerateBindingRedirects>true</AutoGenerateBindingRedirects>
    <RestoreProjectStyle>PackageReference</RestoreProjectStyle>
    $ridElem
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <PlatformTarget>$($dc.PT)</PlatformTarget>
    <Prefer32Bit>$($dc.P32)</Prefer32Bit>
    <Optimize>true</Optimize>
    <OutputPath>bin\Release\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Core" />
  </ItemGroup>
  <ItemGroup>
    <Compile Include="Probe.cs" />
    <Compile Include="Program.cs" />
  </ItemGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
  </ItemGroup>
  <Import Project="`$(MSBuildToolsPath)\Microsoft.CSharp.targets" />
</Project>
"@ | Set-Content "$pDir\LegacyConsolePR.csproj" -Encoding UTF8

    $bOut = & $msbuild "$pDir\LegacyConsolePR.csproj" /restore /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:m 2>&1 | Out-String
    $bOk = ($LASTEXITCODE -eq 0) -and ($bOut -notmatch "MSB3021|MSB3270")
    $outDir = "$pDir\bin\Release"
    $files = Get-NativeFiles $outDir
    if (Test-Path "$outDir\LegacyConsolePR.exe") {
        $runOut = & "$outDir\LegacyConsolePR.exe" 2>&1 | Out-String
        $runOk = ($LASTEXITCODE -eq 0) -and ($runOut -match "OK\|64bit=$($dc.Expect64)")
    } else {
        $runOut = "EXE_MISSING"
        $runOk = $false
    }
    $cleanX86 = (-not $dc.ForbidX86) -or (-not ($files -match "win-x86"))
    $cleanX64 = (-not $dc.ForbidX64) -or (-not ($files -match "win-x64"))
    Add-Result "D10-$($dc.Sub)" "Legacy 15.0 PR Console ($($dc.Sub))" ($bOk -and $runOk -and $cleanX86 -and $cleanX64) "files=$($files -join ',') | run=$($runOut.Trim())"
}

# D11: Legacy ASP.NET WebApp with PackageReference (using Imageflow.Net.All -> 3 Windows DLLs)
$d11Dir = Join-Path $WorkDir "D11_WebAppPR"
New-Item -ItemType Directory -Force -Path $d11Dir | Out-Null
Set-Content "$d11Dir\Probe.cs" $sharedRunCode -Encoding UTF8
Set-Content "$d11Dir\Web.config" $webConfigXml -Encoding UTF8
@"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="15.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{22222222-2222-2222-2222-222222222222}</ProjectGuid>
    <ProjectTypeGuids>{349c5851-65df-11da-9384-00065b846f21};{fae04ec0-301f-11d3-bf4b-00c04f79efbc}</ProjectTypeGuids>
    <OutputType>Library</OutputType>
    <RootNamespace>WebAppPR</RootNamespace>
    <AssemblyName>WebAppPR</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
    <RestoreProjectStyle>PackageReference</RestoreProjectStyle>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <Optimize>true</Optimize>
    <OutputPath>bin\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Core" />
    <Reference Include="System.Web" />
  </ItemGroup>
  <ItemGroup>
    <Compile Include="Probe.cs" />
    <Content Include="Web.config" />
  </ItemGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
  </ItemGroup>
  <Import Project="`$(MSBuildBinPath)\Microsoft.CSharp.targets" />
  <Import Project="$vsWebTargets" />
</Project>
"@ | Set-Content "$d11Dir\WebAppPR.csproj" -Encoding UTF8

$bOut11 = & $msbuild "$d11Dir\WebAppPR.csproj" /restore /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:m 2>&1 | Out-String
$bOk11 = ($LASTEXITCODE -eq 0) -and ($bOut11 -notmatch "MSB3021|MSB3270")
$binFiles11 = Get-NativeFiles "$d11Dir\bin"
$rootPolluted11 = Test-Path "$d11Dir\runtimes"

$ciOut11 = "$WorkDir\D11_CIOut"
$null = & $msbuild "$d11Dir\WebAppPR.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" "/p:OutDir=$ciOut11\" /nologo /v:m 2>&1 | Out-String
$ciOk11 = ($LASTEXITCODE -eq 0)
$ciSiteRoot11 = "$ciOut11\_PublishedWebsites\WebAppPR"
$ciFiles11 = Get-NativeFiles $ciSiteRoot11
$ciNoRootPollution11 = -not (Test-Path "$ciSiteRoot11\runtimes")

$pubSite11 = "$WorkDir\D11_WebPublish"
$pubLog11 = & $msbuild "$d11Dir\WebAppPR.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /p:DeployOnBuild=true /p:DeployDefaultTarget=WebPublish /p:WebPublishMethod=FileSystem "/p:publishUrl=$pubSite11" /nologo /v:m 2>&1 | Out-String
$pubOk11 = ($LASTEXITCODE -eq 0) -and ($pubLog11 -notmatch "MSB3021|MSB3270")
$pubFiles11 = Get-NativeFiles $pubSite11
$pubNoRootPollution11 = -not (Test-Path "$pubSite11\runtimes")

$iis64_11 = & $host64 $pubSite11 "bin" "bin\WebAppPR.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$iis64Ok11 = ($LASTEXITCODE -eq 0) -and ($iis64_11 -match "OK\|64bit=True")
$iis32_11 = & $host32 $pubSite11 "bin" "bin\WebAppPR.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$iis32Ok11 = ($LASTEXITCODE -eq 0) -and ($iis32_11 -match "OK\|64bit=False")

$ok11 = $bOk11 -and (-not $rootPolluted11) -and $ciOk11 -and $ciNoRootPollution11 -and $pubOk11 -and $pubNoRootPollution11 -and $iis64Ok11 -and $iis32Ok11 -and ($pubFiles11.Count -eq 3) -and ($pubFiles11 -contains "bin/runtimes/win-x64/native/imageflow.dll") -and ($pubFiles11 -contains "bin/runtimes/win-x86/native/imageflow.dll") -and ($pubFiles11 -contains "bin/runtimes/win-arm64/native/imageflow.dll")
Add-Result "D11-WebAppPR" "Legacy 15.0 PR WebApp (Build + _CopyWebApp + FileSystemPublish + IIS 64/32)" $ok11 "pub=$($pubFiles11 -join ',') | rootClean=$(-not $rootPolluted11 -and $pubNoRootPollution11 -and $ciNoRootPollution11)"

# ==============================================================================
# GROUP E: Legacy ToolsVersion="12.0" packages.config (nuget.exe + MSBuild)
# ==============================================================================
Write-Host "`n=== GROUP E: Legacy ToolsVersion=12.0 packages.config ===" -ForegroundColor Cyan
$eRoot = Join-Path $WorkDir "E_PackagesConfig"
$ePkgs = Join-Path $eRoot "packages"
New-Item -ItemType Directory -Force -Path $eRoot | Out-Null

& $nugetExe install TestWrapper.Imageflow -Version 1.0.0 -Framework net472 -Prerelease -OutputDirectory $ePkgs -ConfigFile $nugetConfigPath -NoHttpCache | Out-Null
if ($LASTEXITCODE -ne 0) { throw "nuget.exe install failed for packages.config test" }

# Also verify Imageflow.Net.All itself installs cleanly via nuget.exe packages.config on net472
$eAllPkgs = Join-Path $eRoot "packages-all"
& $nugetExe install Imageflow.Net.All -Version $PackageVersion -Framework net472 -Prerelease -OutputDirectory $eAllPkgs -ConfigFile $nugetConfigPath -NoHttpCache | Out-Null
$eAllOk = ($LASTEXITCODE -eq 0) -and
    (Test-Path (Join-Path $eAllPkgs "Imageflow.NativeRuntime.win-x86_64.$PackageVersion\build\net45\Imageflow.NativeRuntime.win-x86_64.targets")) -and
    (Test-Path (Join-Path $eAllPkgs "Imageflow.NativeRuntime.win-x86.$PackageVersion\build\net45\Imageflow.NativeRuntime.win-x86.targets")) -and
    (Test-Path (Join-Path $eAllPkgs "Imageflow.NativeRuntime.win-arm64.$PackageVersion\build\net45\Imageflow.NativeRuntime.win-arm64.targets"))
Add-Result "E11-PkgCfgNetAll" "nuget.exe install Imageflow.Net.All -Framework net472 installs all 3 Windows build/net45 targets" $eAllOk "exit=$LASTEXITCODE"

$installedDirs = Get-ChildItem $ePkgs -Directory
$pkgEntries = foreach ($d in $installedDirs) {
    if ($d.Name -match '^(.+?)\.(\d+\.\d+.*)$') {
        "  <package id=`"$($Matches[1])`" version=`"$($Matches[2])`" targetFramework=`"net472`" />"
    }
}
$packagesConfigXml = @"
<?xml version="1.0" encoding="utf-8"?>
<packages>
$($pkgEntries -join "`r`n")
</packages>
"@

$managedRefs = [System.Collections.Generic.List[string]]::new()
$targetImports = [System.Collections.Generic.List[string]]::new()
foreach ($d in $installedDirs) {
    $libCandidates = @("lib\net472", "lib\net471", "lib\net47", "lib\net462", "lib\net461", "lib\net46", "lib\net45", "lib\netstandard2.0")
    $chosenLib = $null
    foreach ($cand in $libCandidates) {
        $full = Join-Path $d.FullName $cand
        if (Test-Path $full) {
            $dlls = @(Get-ChildItem $full -Filter "*.dll" -ErrorAction SilentlyContinue)
            if ($dlls.Count -gt 0) { $chosenLib = $dlls; break }
        }
    }
    if ($chosenLib) {
        foreach ($dll in $chosenLib) {
            $asmName = [System.IO.Path]::GetFileNameWithoutExtension($dll.Name)
            $relPath = "..\packages\" + $dll.FullName.Substring($ePkgs.Length + 1)
            $managedRefs.Add("    <Reference Include=`"$asmName`"><HintPath>$relPath</HintPath></Reference>")
        }
    }
    foreach ($btfm in @("build\net472", "build\net462", "build\net461", "build\net45", "build")) {
        $bdir = Join-Path $d.FullName $btfm
        if (Test-Path $bdir) {
            $tfiles = @(Get-ChildItem $bdir -Filter "*.targets" -ErrorAction SilentlyContinue)
            if ($tfiles.Count -gt 0) {
                foreach ($tf in $tfiles) {
                    $relT = "..\packages\" + $tf.FullName.Substring($ePkgs.Length + 1)
                    $targetImports.Add("  <Import Project=`"$relT`" Condition=`"Exists('$relT')`" />")
                }
                break
            }
        }
    }
}

$e12Cases = @(
    @{ Sub = "AnyCPU_P32True";  PT = "AnyCPU"; P32 = "true";  Expect64 = $false; ForbidX86 = $false; ForbidX64 = $false },
    @{ Sub = "AnyCPU_P32False"; PT = "AnyCPU"; P32 = "false"; Expect64 = $true;  ForbidX86 = $false; ForbidX64 = $false },
    @{ Sub = "x64";             PT = "x64";    P32 = "false"; Expect64 = $true;  ForbidX86 = $true;  ForbidX64 = $false },
    @{ Sub = "x86";             PT = "x86";    P32 = "false"; Expect64 = $false; ForbidX86 = $false; ForbidX64 = $true  }
)
foreach ($ec in $e12Cases) {
    $pDir = Join-Path $eRoot "E12_Console_$($ec.Sub)"
    New-Item -ItemType Directory -Force -Path $pDir | Out-Null
    Set-Content "$pDir\packages.config" $packagesConfigXml -Encoding UTF8
    Set-Content "$pDir\Probe.cs" $sharedRunCode -Encoding UTF8
    Set-Content "$pDir\Program.cs" $consoleMain -Encoding UTF8
    @"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="12.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{33333333-3333-3333-3333-333333333333}</ProjectGuid>
    <OutputType>Exe</OutputType>
    <RootNamespace>LegacyPkgCfgConsole</RootNamespace>
    <AssemblyName>LegacyPkgCfgConsole</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
    <AutoGenerateBindingRedirects>true</AutoGenerateBindingRedirects>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <PlatformTarget>$($ec.PT)</PlatformTarget>
    <Prefer32Bit>$($ec.P32)</Prefer32Bit>
    <Optimize>true</Optimize>
    <OutputPath>bin\Release\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Core" />
    <Reference Include="System.Numerics" />
$($managedRefs -join "`r`n")
  </ItemGroup>
  <ItemGroup>
    <Compile Include="Probe.cs" />
    <Compile Include="Program.cs" />
    <None Include="packages.config" />
  </ItemGroup>
  <Import Project="`$(MSBuildToolsPath)\Microsoft.CSharp.targets" />
$($targetImports -join "`r`n")
</Project>
"@ | Set-Content "$pDir\LegacyPkgCfgConsole.csproj" -Encoding UTF8

    & $nugetExe restore "$pDir\packages.config" -PackagesDirectory $ePkgs -ConfigFile $nugetConfigPath | Out-Null
    $bOut = & $msbuild "$pDir\LegacyPkgCfgConsole.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:m 2>&1 | Out-String
    $bOk = ($LASTEXITCODE -eq 0) -and ($bOut -notmatch "MSB3021|MSB3270")
    $outDir = "$pDir\bin\Release"
    $files = Get-NativeFiles $outDir
    if (Test-Path "$outDir\LegacyPkgCfgConsole.exe") {
        $runOut = & "$outDir\LegacyPkgCfgConsole.exe" 2>&1 | Out-String
        $runOk = ($LASTEXITCODE -eq 0) -and ($runOut -match "OK\|64bit=$($ec.Expect64)")
    } else {
        $runOut = "EXE_MISSING: $($bOut.Trim())"
        $runOk = $false
    }
    $cleanX86 = (-not $ec.ForbidX86) -or (-not ($files -match "win-x86"))
    $cleanX64 = (-not $ec.ForbidX64) -or (-not ($files -match "win-x64"))
    Add-Result "E12-$($ec.Sub)" "Legacy 12.0 packages.config Console ($($ec.Sub))" ($bOk -and $runOk -and $cleanX86 -and $cleanX64) "files=$($files -join ',') | run=$($runOut.Trim())"
}

$e13Dir = Join-Path $eRoot "E13_WebAppPkgCfg"
New-Item -ItemType Directory -Force -Path $e13Dir | Out-Null
Set-Content "$e13Dir\packages.config" $packagesConfigXml -Encoding UTF8
Set-Content "$e13Dir\Probe.cs" $sharedRunCode -Encoding UTF8
Set-Content "$e13Dir\Web.config" $webConfigXml -Encoding UTF8
@"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="12.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{44444444-4444-4444-4444-444444444444}</ProjectGuid>
    <ProjectTypeGuids>{349c5851-65df-11da-9384-00065b846f21};{fae04ec0-301f-11d3-bf4b-00c04f79efbc}</ProjectTypeGuids>
    <OutputType>Library</OutputType>
    <RootNamespace>WebAppPkgCfg</RootNamespace>
    <AssemblyName>WebAppPkgCfg</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <Optimize>true</Optimize>
    <OutputPath>bin\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Core" />
    <Reference Include="System.Web" />
    <Reference Include="System.Numerics" />
$($managedRefs -join "`r`n")
  </ItemGroup>
  <ItemGroup>
    <Compile Include="Probe.cs" />
    <Content Include="Web.config" />
    <None Include="packages.config" />
  </ItemGroup>
  <Import Project="`$(MSBuildBinPath)\Microsoft.CSharp.targets" />
  <Import Project="$vsWebTargets" />
$($targetImports -join "`r`n")
</Project>
"@ | Set-Content "$e13Dir\WebAppPkgCfg.csproj" -Encoding UTF8

& $nugetExe restore "$e13Dir\packages.config" -PackagesDirectory $ePkgs -ConfigFile $nugetConfigPath | Out-Null
$bOut13 = & $msbuild "$e13Dir\WebAppPkgCfg.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:m 2>&1 | Out-String
$bOk13 = ($LASTEXITCODE -eq 0) -and ($bOut13 -notmatch "MSB3021|MSB3270")
$rootPolluted13 = Test-Path "$e13Dir\runtimes"

$ciOut13 = "$WorkDir\E13_CIOut"
$null = & $msbuild "$e13Dir\WebAppPkgCfg.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" "/p:OutDir=$ciOut13\" /nologo /v:m 2>&1 | Out-String
$ciOk13 = ($LASTEXITCODE -eq 0)
$ciSiteRoot13 = "$ciOut13\_PublishedWebsites\WebAppPkgCfg"
$ciNoRootPollution13 = -not (Test-Path "$ciSiteRoot13\runtimes")

$pubSite13 = "$WorkDir\E13_WebPublish"
$pubLog13 = & $msbuild "$e13Dir\WebAppPkgCfg.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /p:DeployOnBuild=true /p:DeployDefaultTarget=WebPublish /p:WebPublishMethod=FileSystem "/p:publishUrl=$pubSite13" /nologo /v:m 2>&1 | Out-String
$pubOk13 = ($LASTEXITCODE -eq 0) -and ($pubLog13 -notmatch "MSB3021|MSB3270")
$pubFiles13 = Get-NativeFiles $pubSite13
$pubNoRootPollution13 = -not (Test-Path "$pubSite13\runtimes")

$iis64_13 = & $host64 $pubSite13 "bin" "bin\WebAppPkgCfg.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$iis64Ok13 = ($LASTEXITCODE -eq 0) -and ($iis64_13 -match "OK\|64bit=True")
$iis32_13 = & $host32 $pubSite13 "bin" "bin\WebAppPkgCfg.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$iis32Ok13 = ($LASTEXITCODE -eq 0) -and ($iis32_13 -match "OK\|64bit=False")

$ok13 = $bOk13 -and (-not $rootPolluted13) -and $ciOk13 -and $ciNoRootPollution13 -and $pubOk13 -and $pubNoRootPollution13 -and $iis64Ok13 -and $iis32Ok13 -and ($pubFiles13.Count -eq 2) -and ($pubFiles13 -contains "bin/runtimes/win-x64/native/imageflow.dll") -and ($pubFiles13 -contains "bin/runtimes/win-x86/native/imageflow.dll")
Add-Result "E13-WebAppPkgCfg" "Legacy 12.0 packages.config WebApp (Build + _CopyWebApp + FileSystemPublish + IIS 64/32)" $ok13 "pub=$($pubFiles13 -join ',') | rootClean=$(-not $rootPolluted13 -and $pubNoRootPollution13 -and $ciNoRootPollution13)"

# ==============================================================================
# GROUP F: WebDeploy ZIP, ProjectReference, Incremental/Clean, net462/48, Opt-out, NativeTool
# ==============================================================================
Write-Host "`n=== GROUP F: WebDeploy ZIP, ProjectReference, Incremental, TFMs, Opt-out, NativeTool ===" -ForegroundColor Cyan

# F1: WebDeploy /t:Package ZIP
$pkgZip11 = "$WorkDir\D11_WebDeployPkg\WebAppPR.zip"
& $msbuild "$d11Dir\WebAppPR.csproj" /t:Package /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" "/p:PackageLocation=$pkgZip11" /nologo /v:q | Out-Null
$zip11 = [System.IO.Compression.ZipFile]::OpenRead($pkgZip11)
$zipNative11 = @($zip11.Entries | Where-Object { $_.FullName -match "/imageflow\.dll$" } | Select-Object -ExpandProperty FullName)
$zip11.Dispose()
$zipOnlyInBin11 = ($zipNative11.Count -eq 3) -and (@($zipNative11 | Where-Object { $_ -notmatch "/bin/runtimes/" }).Count -eq 0)

$pkgZip13 = "$WorkDir\E13_WebDeployPkg\WebAppPkgCfg.zip"
& $msbuild "$e13Dir\WebAppPkgCfg.csproj" /t:Package /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" "/p:PackageLocation=$pkgZip13" /nologo /v:q | Out-Null
$zip13 = [System.IO.Compression.ZipFile]::OpenRead($pkgZip13)
$zipNative13 = @($zip13.Entries | Where-Object { $_.FullName -match "/imageflow\.dll$" } | Select-Object -ExpandProperty FullName)
$zip13.Dispose()
$zipOnlyInBin13 = ($zipNative13.Count -eq 2) -and (@($zipNative13 | Where-Object { $_ -notmatch "/bin/runtimes/" }).Count -eq 0)
Add-Result "F1-WebDeployZip" "WebDeploy /t:Package ZIP (PR & packages.config) has ONLY bin/runtimes/*" ($zipOnlyInBin11 -and $zipOnlyInBin13) "PR_count=$($zipNative11.Count) PkgCfg_count=$($zipNative13.Count)"

# F2: SDK ProjectReference EXE -> ClassLib
$prRoot = Join-Path $WorkDir "F2_ProjRef"
New-Item -ItemType Directory -Force -Path "$prRoot\Lib", "$prRoot\Exe" | Out-Null
Set-Content "$prRoot\Lib\Probe.cs" $sharedRunCode -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net472</TargetFramework>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
  </ItemGroup>
</Project>
"@ | Set-Content "$prRoot\Lib\Lib.csproj" -Encoding UTF8
Set-Content "$prRoot\Exe\Program.cs" $consoleMain -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net472</TargetFramework>
    <Prefer32Bit>false</Prefer32Bit>
  </PropertyGroup>
  <ItemGroup>
    <ProjectReference Include="..\Lib\Lib.csproj" />
  </ItemGroup>
</Project>
"@ | Set-Content "$prRoot\Exe\Exe.csproj" -Encoding UTF8
$prOut = "$prRoot\Exe\out"
& dotnet build "$prRoot\Exe\Exe.csproj" -c Release -o $prOut --nologo -v:q | Out-Null
$prRun = & "$prOut\Exe.exe" 2>&1 | Out-String
$prFiles = Get-NativeFiles $prOut
Add-Result "F2-SdkProjRef" "SDK net472 EXE -> ProjectReference -> ClassLib" (($LASTEXITCODE -eq 0) -and ($prRun -match "OK\|64bit=True")) "files=$($prFiles -join ',')"

# F3: Legacy WebApp -> ProjectReference -> Legacy packages.config ClassLib
$lprLib = Join-Path $eRoot "F3_LegacyLib"
$lprWeb = Join-Path $eRoot "F3_LegacyWeb"
New-Item -ItemType Directory -Force -Path $lprLib, $lprWeb | Out-Null
Set-Content "$lprLib\Probe.cs" $sharedRunCode -Encoding UTF8
@"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="12.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{55555555-5555-5555-5555-555555555555}</ProjectGuid>
    <OutputType>Library</OutputType>
    <AssemblyName>LegacyLib</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <Optimize>true</Optimize>
    <OutputPath>bin\Release\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Core" />
    <Reference Include="System.Numerics" />
$($managedRefs -join "`r`n")
  </ItemGroup>
  <ItemGroup><Compile Include="Probe.cs" /></ItemGroup>
  <Import Project="`$(MSBuildToolsPath)\Microsoft.CSharp.targets" />
$($targetImports -join "`r`n")
</Project>
"@ | Set-Content "$lprLib\LegacyLib.csproj" -Encoding UTF8
Set-Content "$lprWeb\Web.config" $webConfigXml -Encoding UTF8
@"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="12.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{66666666-6666-6666-6666-666666666666}</ProjectGuid>
    <ProjectTypeGuids>{349c5851-65df-11da-9384-00065b846f21};{fae04ec0-301f-11d3-bf4b-00c04f79efbc}</ProjectTypeGuids>
    <OutputType>Library</OutputType>
    <AssemblyName>LegacyWebRef</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <Optimize>true</Optimize>
    <OutputPath>bin\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Reference Include="System.Web" />
    <Content Include="Web.config" />
  </ItemGroup>
  <ItemGroup>
    <ProjectReference Include="..\F3_LegacyLib\LegacyLib.csproj">
      <Project>{55555555-5555-5555-5555-555555555555}</Project>
      <Name>LegacyLib</Name>
    </ProjectReference>
  </ItemGroup>
  <Import Project="`$(MSBuildBinPath)\Microsoft.CSharp.targets" />
  <Import Project="$vsWebTargets" />
</Project>
"@ | Set-Content "$lprWeb\LegacyWebRef.csproj" -Encoding UTF8
$pubF3 = "$WorkDir\F3_WebPublish"
& $msbuild "$lprWeb\LegacyWebRef.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /p:DeployOnBuild=true /p:DeployDefaultTarget=WebPublish /p:WebPublishMethod=FileSystem "/p:publishUrl=$pubF3" /nologo /v:q | Out-Null
$filesF3 = Get-NativeFiles $pubF3
$noRootF3 = -not (Test-Path "$pubF3\runtimes")
$iis64_F3 = & $host64 $pubF3 "bin" "bin\LegacyLib.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$iis32_F3 = & $host32 $pubF3 "bin" "bin\LegacyLib.dll" "ImageflowProbe" "Run" 2>&1 | Out-String
$okF3 = $noRootF3 -and ($filesF3.Count -eq 2) -and ($iis64_F3 -match "OK\|64bit=True") -and ($iis32_F3 -match "OK\|64bit=False")
Add-Result "F3-LegacyProjRef" "Legacy 12.0 WebApp -> ProjectReference -> packages.config ClassLib" $okF3 "pub=$($filesF3 -join ',') | rootClean=$noRootF3"

# F4: Incremental Build + Clean + Rebuild on D11 WebApp
$incLog = & $msbuild "$d11Dir\WebAppPR.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:m 2>&1 | Out-String
$incOk = ($LASTEXITCODE -eq 0) -and ($incLog -notmatch "MSB3021|MSB3270")
& $msbuild "$d11Dir\WebAppPR.csproj" /t:Clean /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:q | Out-Null
$afterCleanFiles = Get-NativeFiles "$d11Dir\bin"
& $msbuild "$d11Dir\WebAppPR.csproj" /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /nologo /v:q | Out-Null
$afterRebuildFiles = Get-NativeFiles "$d11Dir\bin"
Add-Result "F4-IncrementalClean" "Incremental Build + Clean + Rebuild on Legacy WebApp" ($incOk -and $afterCleanFiles.Count -eq 0 -and $afterRebuildFiles.Count -eq 3) "afterClean=$($afterCleanFiles.Count) | afterRebuild=$($afterRebuildFiles.Count)"

# F5: SDK net462 & net48 EXEs
foreach ($extraTfm in @("net462", "net48")) {
    $tDir = Join-Path $WorkDir "F5_$extraTfm"
    New-Item -ItemType Directory -Force -Path $tDir | Out-Null
    Set-Content "$tDir\Probe.cs" $sharedRunCode -Encoding UTF8
    Set-Content "$tDir\Program.cs" $consoleMain -Encoding UTF8
    @"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>$extraTfm</TargetFramework>
    <Prefer32Bit>false</Prefer32Bit>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.Net.All" Version="$PackageVersion" />
    <PackageReference Include="Microsoft.NETFramework.ReferenceAssemblies" Version="1.0.3" PrivateAssets="all" />
  </ItemGroup>
</Project>
"@ | Set-Content "$tDir\App.csproj" -Encoding UTF8
    $tOut = "$tDir\out"
    $null = & dotnet build "$tDir\App.csproj" -c Release -o $tOut --nologo 2>&1 | Out-String
    $tFiles = Get-NativeFiles $tOut
    $tRun = if (Test-Path "$tOut\App.exe") { & "$tOut\App.exe" 2>&1 | Out-String } else { "NO_EXE" }
    Add-Result "F5-$extraTfm" "SDK $extraTfm EXE (Prefer32Bit=false)" (($LASTEXITCODE -eq 0) -and ($tRun -match "OK\|64bit=True")) "files=$($tFiles -join ',')"
}

# F6: Opt-out properties
$optDir = Join-Path $WorkDir "F6_OptOut"
New-Item -ItemType Directory -Force -Path $optDir | Out-Null
Set-Content "$optDir\Probe.cs" $sharedRunCode -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net472</TargetFramework>
    <ImageflowCopyNativeWinX86>false</ImageflowCopyNativeWinX86>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="TestWrapper.Imageflow" Version="1.0.0" />
  </ItemGroup>
</Project>
"@ | Set-Content "$optDir\OptOut.csproj" -Encoding UTF8
& dotnet build "$optDir\OptOut.csproj" -c Release -o "$optDir\out" --nologo -v:q | Out-Null
$optFiles = Get-NativeFiles "$optDir\out"
Add-Result "F6a-OptOutArch" "Opt-out ImageflowCopyNativeWinX86=false" (($optFiles.Count -eq 1) -and ($optFiles[0] -eq "runtimes/win-x64/native/imageflow.dll")) "files=$($optFiles -join ',')"

$optAllDir = Join-Path $WorkDir "F6_OptOutAll"
New-Item -ItemType Directory -Force -Path $optAllDir | Out-Null
Set-Content "$optAllDir\Probe.cs" $sharedRunCode -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <TargetFramework>net472</TargetFramework>
    <ImageflowCopyNativeAssets>false</ImageflowCopyNativeAssets>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="TestWrapper.Imageflow" Version="1.0.0" />
  </ItemGroup>
</Project>
"@ | Set-Content "$optAllDir\OptOutAll.csproj" -Encoding UTF8
& dotnet build "$optAllDir\OptOutAll.csproj" -c Release -o "$optAllDir\out" --nologo -v:q | Out-Null
$optAllFiles = Get-NativeFiles "$optAllDir\out"
Add-Result "F6b-OptOutAll" "Opt-out ImageflowCopyNativeAssets=false" ($optAllFiles.Count -eq 0) "files=$($optAllFiles -join ',')"

# F7: Imageflow.NativeTool.win-* in SDK net472 EXE + Legacy WebApp
$toolSdkDir = Join-Path $WorkDir "F7_ToolSdk"
New-Item -ItemType Directory -Force -Path $toolSdkDir | Out-Null
Set-Content "$toolSdkDir\Program.cs" "class Program { static void Main() {} }" -Encoding UTF8
@"
<Project Sdk="Microsoft.NET.Sdk">
  <PropertyGroup>
    <OutputType>Exe</OutputType>
    <TargetFramework>net472</TargetFramework>
    <Prefer32Bit>false</Prefer32Bit>
  </PropertyGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.NativeTool.win-x86_64" Version="$PackageVersion" />
    <PackageReference Include="Imageflow.NativeTool.win-x86" Version="$PackageVersion" />
  </ItemGroup>
</Project>
"@ | Set-Content "$toolSdkDir\ToolApp.csproj" -Encoding UTF8
& dotnet build "$toolSdkDir\ToolApp.csproj" -c Release -o "$toolSdkDir\out" --nologo -v:q | Out-Null
$toolSdkFiles = Get-ToolFiles "$toolSdkDir\out"
$tool64Path = "$toolSdkDir\out\runtimes\win-x64\native\imageflow_tool.exe"
$tool32Path = "$toolSdkDir\out\runtimes\win-x86\native\imageflow_tool.exe"
$t64Ok = (Test-Path $tool64Path) -and ((& $tool64Path --version 2>&1) -or ($LASTEXITCODE -eq 0))
$t32Ok = (Test-Path $tool32Path) -and ((& $tool32Path --version 2>&1) -or ($LASTEXITCODE -eq 0))
Add-Result "F7a-NativeToolSdk" "Imageflow.NativeTool.win-* in SDK net472 EXE" ($t64Ok -and $t32Ok -and ($toolSdkFiles -contains "runtimes/win-x64/native/imageflow_tool.exe") -and ($toolSdkFiles -contains "runtimes/win-x86/native/imageflow_tool.exe")) "files=$($toolSdkFiles -join ',')"

$toolWebDir = Join-Path $WorkDir "F7_ToolWeb"
New-Item -ItemType Directory -Force -Path $toolWebDir | Out-Null
Set-Content "$toolWebDir\Empty.cs" "public class Empty {}" -Encoding UTF8
Set-Content "$toolWebDir\Web.config" $webConfigXml -Encoding UTF8
@"
<?xml version="1.0" encoding="utf-8"?>
<Project ToolsVersion="15.0" DefaultTargets="Build" xmlns="http://schemas.microsoft.com/developer/msbuild/2003">
  <Import Project="`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props" Condition="Exists('`$(MSBuildExtensionsPath)\`$(MSBuildToolsVersion)\Microsoft.Common.props')" />
  <PropertyGroup>
    <Configuration Condition="'`$(Configuration)' == ''">Release</Configuration>
    <Platform Condition="'`$(Platform)' == ''">AnyCPU</Platform>
    <ProjectGuid>{88888888-8888-8888-8888-888888888888}</ProjectGuid>
    <ProjectTypeGuids>{349c5851-65df-11da-9384-00065b846f21};{fae04ec0-301f-11d3-bf4b-00c04f79efbc}</ProjectTypeGuids>
    <OutputType>Library</OutputType>
    <AssemblyName>ToolWeb</AssemblyName>
    <TargetFrameworkVersion>v4.7.2</TargetFrameworkVersion>
    <RestoreProjectStyle>PackageReference</RestoreProjectStyle>
  </PropertyGroup>
  <PropertyGroup Condition="'`$(Configuration)|`$(Platform)' == 'Release|AnyCPU'">
    <Optimize>true</Optimize>
    <OutputPath>bin\</OutputPath>
  </PropertyGroup>
  <ItemGroup>
    <Reference Include="System" />
    <Compile Include="Empty.cs" />
    <Content Include="Web.config" />
  </ItemGroup>
  <ItemGroup>
    <PackageReference Include="Imageflow.NativeTool.win-x86_64" Version="$PackageVersion" />
    <PackageReference Include="Imageflow.NativeTool.win-x86" Version="$PackageVersion" />
  </ItemGroup>
  <Import Project="`$(MSBuildBinPath)\Microsoft.CSharp.targets" />
  <Import Project="$vsWebTargets" />
</Project>
"@ | Set-Content "$toolWebDir\ToolWeb.csproj" -Encoding UTF8
$pubToolWeb = "$WorkDir\F7_ToolWebPublish"
& $msbuild "$toolWebDir\ToolWeb.csproj" /restore /t:Build /p:Configuration=Release "/p:VisualStudioVersion=$vsMajor" /p:DeployOnBuild=true /p:DeployDefaultTarget=WebPublish /p:WebPublishMethod=FileSystem "/p:publishUrl=$pubToolWeb" /nologo /v:q | Out-Null
$toolWebFiles = Get-ToolFiles $pubToolWeb
$toolWebRootClean = -not (Test-Path "$pubToolWeb\runtimes")
Add-Result "F7b-NativeToolWeb" "Imageflow.NativeTool.win-* in Legacy WebApp (bin/runtimes only, 0 root pollution)" ($toolWebRootClean -and ($toolWebFiles.Count -eq 2) -and ($toolWebFiles -contains "bin/runtimes/win-x64/native/imageflow_tool.exe") -and ($toolWebFiles -contains "bin/runtimes/win-x86/native/imageflow_tool.exe")) "pub=$($toolWebFiles -join ',') | rootClean=$toolWebRootClean"

# ==============================================================================
# SUMMARY
# ==============================================================================
Write-Host "`n================ VERIFICATION MATRIX SUMMARY ================" -ForegroundColor Yellow
$passed = @($results | Where-Object { $_.Status -eq "PASS" }).Count
$failed = @($results | Where-Object { $_.Status -eq "FAIL" }).Count
Write-Host "TOTAL: $($results.Count) | PASS: $passed | FAIL: $failed"
$results | Format-Table Cell, Status, Scenario -AutoSize

if ($failed -gt 0) {
    Write-Host "`n--- FAILURES ---" -ForegroundColor Red
    $results | Where-Object { $_.Status -eq "FAIL" } | Format-List
    exit 1
}
exit 0
