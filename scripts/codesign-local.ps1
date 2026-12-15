<#
.SYNOPSIS
    本地开发用代码签名证书：创建 / 信任 / 签名 / 查看 / 移除。

.DESCRIPTION
    为 Steamserver-Downloader 的本地测试创建一个自签名代码签名证书，导入到当前用户
    的「受信任根证书」和「受信任发布者」存储，并用它对 exe 做 Authenticode 签名。

    证书与私钥默认存放在仓库内已被 .gitignore 忽略的目录：
        .codesign\Steamserver-Downloader\
    仅用于本机开发测试，不要用于正式发布。

.EXAMPLE
    pwsh -File scripts/codesign-local.ps1 -Action Create
        创建（或复用）开发证书并安装信任链。

.EXAMPLE
    pwsh -File scripts/codesign-local.ps1 -Action Sign
        对默认产物签名（优先 target\release，其次 dist），并校验签名。

.EXAMPLE
    pwsh -File scripts/codesign-local.ps1 -Action Sign -SignPath .\dist\Steamserver-Downloader.exe
        对指定 exe 签名。

.EXAMPLE
    pwsh -File scripts/codesign-local.ps1 -Action Status
        查看证书、信任状态和当前产物的签名状态。

.EXAMPLE
    pwsh -File scripts/codesign-local.ps1 -Action Remove
        移除信任链、删除证书和导出的密钥文件。
#>
[CmdletBinding()]
param(
    [ValidateSet('Create', 'Sign', 'Status', 'Remove')]
    [string]$Action = 'Create',

    # 要签名的 exe；省略时自动在 target\release 与 dist 中查找。
    [string]$SignPath,

    [string]$Subject = 'CN=Steamserver-Downloader Dev, O=Steamserver-Downloader, C=CN',

    # 证书与密钥的存放目录；默认仓库内 .codesign\Steamserver-Downloader（已被 .gitignore 忽略）。
    [string]$CertDir,

    # PFX 导出密码；省略时自动生成并保存到同目录的 .password.txt。
    [string]$PfxPassword,

    # 可选时间戳服务器（自签本地测试通常不需要）。例如 http://timestamp.digicert.com
    [string]$TimestampUrl,

    # 删除旧证书并重新创建。
    [switch]$Recreate,

    # 同时写入本机（LocalMachine）受信任存储，需要管理员权限。
    [switch]$Machine
)

$ErrorActionPreference = 'Stop'

$root = Split-Path -Parent $PSScriptRoot
if (-not $CertDir) {
    $CertDir = Join-Path $root '.codesign\Steamserver-Downloader'
}
$friendlyName = 'Steamserver-Downloader Local Dev Signing'
$certDir = $CertDir
$cerPath = Join-Path $certDir 'dev-codesign.cer'
$pfxPath = Join-Path $certDir 'dev-codesign.pfx'
$pwdPath = Join-Path $certDir 'dev-codesign.pfx.password.txt'

function Get-DevCert {
    Get-ChildItem Cert:\CurrentUser\My -CodeSigningCert -ErrorAction SilentlyContinue |
        Where-Object { $_.Subject -eq $Subject -and $_.HasPrivateKey } |
        Sort-Object NotAfter -Descending |
        Select-Object -First 1
}

function Get-TrustStatus {
    param([string]$Thumbprint)
    [pscustomobject]@{
        Root             = [bool](Get-ChildItem Cert:\CurrentUser\Root            -ErrorAction SilentlyContinue | Where-Object Thumbprint -eq $Thumbprint)
        TrustedPublisher = [bool](Get-ChildItem Cert:\CurrentUser\TrustedPublisher -ErrorAction SilentlyContinue | Where-Object Thumbprint -eq $Thumbprint)
    }
}

function Export-DevCert {
    param([System.Security.Cryptography.X509Certificates.X509Certificate2]$Cert)
    New-Item -ItemType Directory -Force -Path $certDir | Out-Null
    Export-Certificate -Cert $Cert -FilePath $cerPath -Force | Out-Null

    if (-not $PfxPassword) {
        if (Test-Path -LiteralPath $pwdPath) {
            $script:PfxPassword = (Get-Content -LiteralPath $pwdPath -Raw).Trim()
        }
        else {
            $bytes = New-Object 'byte[]' 24
            [System.Security.Cryptography.RandomNumberGenerator]::Fill($bytes)
            $script:PfxPassword = [Convert]::ToBase64String($bytes)
            [System.IO.File]::WriteAllText($pwdPath, $script:PfxPassword, [System.Text.UTF8Encoding]::new($false))
        }
    }

    $secure = ConvertTo-SecureString -String $PfxPassword -AsPlainText -Force
    Export-PfxCertificate -Cert $Cert -FilePath $pfxPath -Password $secure -Force | Out-Null
    Write-Host "  公钥证书: $cerPath"
    Write-Host "  私钥 PFX: $pfxPath"
    Write-Host "  PFX 密码: $pwdPath"
}

function Install-Trust {
    param([System.Security.Cryptography.X509Certificates.X509Certificate2]$Cert)
    # 用 certutil 写入，避免 Import-Certificate / X509Store.Add 在 Root 存储弹出「安全警告」确认框。
    $targets = @(
        @('CurrentUser', 'Root'),
        @('CurrentUser', 'TrustedPublisher')
    )
    if ($Machine) {
        $targets += @(
            @('LocalMachine', 'Root'),
            @('LocalMachine', 'TrustedPublisher')
        )
    }
    foreach ($t in $targets) {
        $scope = $t[0]; $name = $t[1]
        $loc = "Cert:\$scope\$name"
        $exists = Get-ChildItem $loc -ErrorAction SilentlyContinue | Where-Object Thumbprint -eq $Cert.Thumbprint
        if ($exists) {
            Write-Host "  已存在 $scope\$name"
            continue
        }
        if ($scope -eq 'CurrentUser') {
            & certutil -addstore -user -f $name $cerPath *> $null
        }
        else {
            & certutil -addstore -f $name $cerPath *> $null
        }
        if ($LASTEXITCODE -ne 0) {
            throw "certutil 添加 $scope\$name 失败（exit $LASTEXITCODE）。"
        }
        Write-Host "  已导入 $scope\$name"
    }
}

function Uninstall-Trust {
    param([string]$Thumbprint)
    foreach ($scope in @('CurrentUser', 'LocalMachine')) {
        foreach ($name in @('Root', 'TrustedPublisher')) {
            $loc = "Cert:\$scope\$name"
            $exists = Get-ChildItem $loc -ErrorAction SilentlyContinue | Where-Object Thumbprint -eq $Thumbprint
            if (-not $exists) { continue }
            if ($scope -eq 'CurrentUser') {
                & certutil -delstore -user $name $Thumbprint *> $null
            }
            else {
                & certutil -delstore $name $Thumbprint *> $null
            }
            Write-Host "  已移除 $scope\$name"
        }
    }
}

function Resolve-SignTarget {
    if ($SignPath) {
        if (-not (Test-Path -LiteralPath $SignPath -PathType Leaf)) {
            throw "找不到要签名的文件: $SignPath"
        }
        return (Resolve-Path -LiteralPath $SignPath).Path
    }
    $candidates = @(
        (Join-Path $root 'target\release\steamserver-downloader.exe'),
        (Join-Path $root 'dist\Steamserver-Downloader.exe')
    )
    foreach ($c in $candidates) {
        if (Test-Path -LiteralPath $c -PathType Leaf) { return (Resolve-Path -LiteralPath $c).Path }
    }
    throw '找不到可签名产物，请用 -SignPath 指定 exe 路径。'
}

switch ($Action) {
    'Create' {
        Write-Host '== 创建/准备本地代码签名证书 =='
        New-Item -ItemType Directory -Force -Path $certDir | Out-Null

        $cert = Get-DevCert
        if ($cert -and $Recreate) {
            Write-Host "  删除旧证书: $($cert.Thumbprint)"
            Uninstall-Trust -Thumbprint $cert.Thumbprint
            Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force
            $cert = $null
        }

        if (-not $cert) {
            $cert = New-SelfSignedCertificate `
                -Type CodeSigningCert `
                -Subject $Subject `
                -FriendlyName $friendlyName `
                -CertStoreLocation Cert:\CurrentUser\My `
                -KeyExportPolicy Exportable `
                -KeyLength 2048 `
                -HashAlgorithm SHA256 `
                -NotAfter (Get-Date).AddYears(10)
            Write-Host "  已创建新证书: $($cert.Thumbprint)"
        }
        else {
            Write-Host "  复用已有证书: $($cert.Thumbprint)"
        }

        Export-DevCert -Cert $cert
        Install-Trust -Cert $cert

        $trust = Get-TrustStatus -Thumbprint $cert.Thumbprint
        Write-Host ''
        Write-Host '== 完成 =='
        Write-Host ("  主题: {0}" -f $cert.Subject)
        Write-Host ("  指纹: {0}" -f $cert.Thumbprint)
        Write-Host ("  到期: {0}" -f $cert.NotAfter)
        Write-Host ("  受信任根: {0}  受信任发布者: {1}" -f $trust.Root, $trust.TrustedPublisher)
    }

    'Sign' {
        Write-Host '== 对产物签名 =='
        $cert = Get-DevCert
        if (-not $cert) {
            throw '还没有开发证书，请先运行: pwsh -File scripts/codesign-local.ps1 -Action Create'
        }
        $target = Resolve-SignTarget
        Write-Host "  目标文件: $target"
        Write-Host "  使用证书: $($cert.Thumbprint)"

        $signParams = @{
            FilePath      = $target
            Certificate   = $cert
            HashAlgorithm = 'SHA256'
        }
        if ($TimestampUrl) { $signParams.TimestampServer = $TimestampUrl }

        $result = Set-AuthenticodeSignature @signParams
        $result | Format-List Status, StatusMessage, Path

        $verify = Get-AuthenticodeSignature -FilePath $target
        Write-Host ("  校验结果: {0}" -f $verify.Status)
        Write-Host ("  签名主体: {0}" -f $verify.SignerCertificate.Subject)

        if ($verify.Status -ne 'Valid') {
            Write-Warning '签名状态不是 Valid：请确认已运行 -Action Create 安装信任链。'
        }
    }

    'Status' {
        Write-Host '== 本地签名证书状态 =='
        $cert = Get-DevCert
        if (-not $cert) {
            Write-Host '  未找到开发证书。运行 -Action Create 创建。'
            break
        }
        $trust = Get-TrustStatus -Thumbprint $cert.Thumbprint
        Write-Host ("  主题: {0}" -f $cert.Subject)
        Write-Host ("  指纹: {0}" -f $cert.Thumbprint)
        Write-Host ("  到期: {0}" -f $cert.NotAfter)
        Write-Host ("  受信任根: {0}  受信任发布者: {1}" -f $trust.Root, $trust.TrustedPublisher)

        try {
            $target = Resolve-SignTarget
            $sig = Get-AuthenticodeSignature -FilePath $target
            Write-Host ''
            Write-Host ("  产物: {0}" -f $target)
            Write-Host ("  签名状态: {0}" -f $sig.Status)
            if ($sig.SignerCertificate) {
                Write-Host ("  签名主体: {0}" -f $sig.SignerCertificate.Subject)
            }
        }
        catch {
            Write-Host "  （未找到可检查的产物：$($_.Exception.Message)）"
        }
    }

    'Remove' {
        Write-Host '== 移除本地签名证书 =='
        $cert = Get-DevCert
        if ($cert) {
            Uninstall-Trust -Thumbprint $cert.Thumbprint
            Remove-Item -LiteralPath "Cert:\CurrentUser\My\$($cert.Thumbprint)" -Force
            Write-Host "  已删除证书: $($cert.Thumbprint)"
        }
        else {
            Write-Host '  未找到开发证书。'
        }
        foreach ($file in @($cerPath, $pfxPath, $pwdPath)) {
            if (Test-Path -LiteralPath $file) {
                Remove-Item -LiteralPath $file -Force
                Write-Host "  已删除文件: $file"
            }
        }
    }
}
