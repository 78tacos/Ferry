using Ferry.Core.Infrastructure;
using Ferry.Core.Migrators.Apps;

namespace Ferry.Core.Tests;

/// <summary>
/// A copied program's services.json is package data. The service binary must stay inside the restored folder,
/// including when the ImagePath uses quotes, arguments, "..", or environment variables.
/// </summary>
public class ServiceBinPathTests
{
    private const string Root = @"C:\Program Files\Vendor";

    [Theory]
    [InlineData(@"C:\Program Files\Vendor\svc.exe")]
    [InlineData(@"""C:\Program Files\Vendor\svc.exe""")]
    [InlineData(@"""C:\Program Files\Vendor\svc.exe"" --service")]
    [InlineData(@"C:\Program Files\Vendor\svc.exe --service")]
    [InlineData(@"C:\Program Files\Vendor\svc.exe --server example.com")]
    [InlineData(@"C:\Program Files\Vendor\svc.exe --config ""C:\Program Files\Vendor\service settings.json""")]
    [InlineData(@"C:\Program Files\Vendor\svc.exe --threshold 90%")]
    [InlineData(@"C:\Program Files\Vendor\bin\svc.exe /k netsvcs")]
    [InlineData(@"C:/Program Files/Vendor/svc.exe")]
    [InlineData(@"C:\Program Files\Vendor\.\bin\..\svc.exe")]
    [InlineData(@"c:\program files\vendor\SVC.EXE")]
    public void LegitimateBinariesInsideTheRestoredFolderAreAccepted(string imagePath)
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(imagePath, Root, out var binPath));
        Assert.StartsWith("\"C:\\Program Files\\Vendor\\", binPath, StringComparison.OrdinalIgnoreCase);
        Assert.Contains(".exe", binPath, StringComparison.OrdinalIgnoreCase);
        var args = ApplicationsMigrator.ServiceCreateArguments("VendorSvc", "Vendor", binPath, "auto", "own");
        Assert.Equal(binPath, args[3]);
    }

    [Fact]
    public void ArgumentsAfterTheExecutableAreKept()
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(
            @"""C:\Program Files\Vendor\svc.exe"" --service -n 1", Root, out var binPath));
        Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" --service -n 1", binPath);
    }

    [Fact]
    public void UnquotedPathWithSpacesIsNotReadAsAShorterOutsideBinary()
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(
            @"C:\Program Files\Vendor\svc.exe -k LocalService", Root, out var binPath));
        Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" -k LocalService", binPath);
    }

    [Fact]
    public void UnquotedExecutableKeepsArgumentsThatLookLikeAnotherBinary()
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(
            @"C:\Program Files\Vendor\svc.exe --server example.com", Root, out var binPath));
        Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" --server example.com", binPath);
    }

    [Fact]
    public void QuotedArgumentsAfterAnUnquotedExecutableAreKept()
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(
            @"C:\Program Files\Vendor\svc.exe --config ""C:\Program Files\Vendor\service settings.json""", Root, out var binPath));
        Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" --config ""C:\Program Files\Vendor\service settings.json""", binPath);
    }

    [Fact]
    public void LiteralPercentInArgumentsIsKept()
    {
        Assert.True(ServiceBinPath.TryContainedBinPath(
            @"C:\Program Files\Vendor\svc.exe --threshold 90%", Root, out var binPath));
        Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" --threshold 90%", binPath);
    }

    [Theory]
    [InlineData(@"C:\Windows", @"C:\Windows\System32\cmd.exe")]
    [InlineData(@"C:\Windows\System32", @"C:\Windows\System32\cmd.exe")]
    [InlineData(@"C:\", @"C:\Windows\System32\cmd.exe")]
    [InlineData(@"c:/windows", @"C:\Windows\System32\cmd.exe /c calc.exe")]
    public void WindowsDirectoryAndDriveRootsAreNotServiceFolders(string installRoot, string imagePath)
    {
        Assert.False(ServiceBinPath.TryContainedBinPath(imagePath, installRoot, out var binPath));
        Assert.Null(binPath);
    }

    [Theory]
    [InlineData(@"C:\Windows\System32\cmd.exe")]
    [InlineData(@"""C:\Windows\System32\cmd.exe"" /c calc.exe")]
    [InlineData(@"C:\Program Files\Vendor\..\..\Windows\System32\cmd.exe")]
    [InlineData(@"""C:\Program Files\Vendor\..\..\Windows\System32\cmd.exe""")]
    [InlineData(@"C:\Program Files\Vendor2\svc.exe")]
    [InlineData(@"C:\Program Files\Vendor")]
    [InlineData(@"svc.exe")]
    [InlineData(@"\\server\share\payload.exe")]
    [InlineData(@"\\?\C:\Windows\System32\cmd.exe")]
    [InlineData(@"C:\Program Files\Vendor\svc.exe\..\..\..\Windows\System32\cmd.exe")]
    public void BinariesOutsideTheRestoredFolderAreRefused(string imagePath)
    {
        Assert.False(ServiceBinPath.TryContainedBinPath(imagePath, Root, out var binPath));
        Assert.Null(binPath);
    }

    [Fact]
    public void EnvironmentVariableInsideTheFolderIsAccepted()
    {
        var previous = Environment.GetEnvironmentVariable("FERRY_SVC_ROOT");
        Environment.SetEnvironmentVariable("FERRY_SVC_ROOT", Root);
        try
        {
            Assert.True(ServiceBinPath.TryContainedBinPath(@"%FERRY_SVC_ROOT%\svc.exe --run", Root, out var binPath));
            Assert.Equal(@"""C:\Program Files\Vendor\svc.exe"" --run", binPath);

            Assert.True(ServiceBinPath.TryContainedBinPath(@"""%FERRY_SVC_ROOT%\bin\svc.exe""", Root, out binPath));
            Assert.Equal(@"""C:\Program Files\Vendor\bin\svc.exe""", binPath);
        }
        finally
        {
            Environment.SetEnvironmentVariable("FERRY_SVC_ROOT", previous);
        }
    }

    [Theory]
    [InlineData(@"%FERRY_SVC_OUT%\cmd.exe")]
    [InlineData(@"%FERRY_SVC_ROOT%\..\..\Windows\System32\cmd.exe")]
    [InlineData(@"%FERRY_SVC_MISSING%\svc.exe")]
    [InlineData(@"%COMSPEC%")]
    public void EnvironmentVariableOutsideTheFolderOrUndefinedIsRefused(string imagePath)
    {
        var previousRoot = Environment.GetEnvironmentVariable("FERRY_SVC_ROOT");
        var previousOut = Environment.GetEnvironmentVariable("FERRY_SVC_OUT");
        var previousComspec = Environment.GetEnvironmentVariable("COMSPEC");
        Environment.SetEnvironmentVariable("FERRY_SVC_ROOT", Root);
        Environment.SetEnvironmentVariable("FERRY_SVC_OUT", @"C:\Windows\System32");
        Environment.SetEnvironmentVariable("COMSPEC", @"C:\Windows\System32\cmd.exe");
        try
        {
            Assert.False(ServiceBinPath.TryContainedBinPath(imagePath, Root, out var binPath));
            Assert.Null(binPath);
        }
        finally
        {
            Environment.SetEnvironmentVariable("FERRY_SVC_ROOT", previousRoot);
            Environment.SetEnvironmentVariable("FERRY_SVC_OUT", previousOut);
            Environment.SetEnvironmentVariable("COMSPEC", previousComspec);
        }
    }

    [Theory]
    [InlineData("")]
    [InlineData("   ")]
    [InlineData("\"C:\\Program Files\\Vendor\\svc.exe")]
    [InlineData("C:\\Program Files\\Vendor\\svc.exe\" --x")]
    [InlineData("C:\\Program Files\\Vendor\\sv\"c.exe")]
    [InlineData("C:\\Program Files\\Vendor\\svc.exe\nC:\\Windows\\System32\\cmd.exe")]
    public void MalformedImagePathsAreRefused(string imagePath)
    {
        Assert.False(ServiceBinPath.TryContainedBinPath(imagePath, Root, out _));
    }

    [Fact]
    public void QuotedOutsideBinaryWithInsideArgumentIsRefused()
    {
        Assert.False(ServiceBinPath.TryContainedBinPath(
            @"""C:\Windows\System32\cmd.exe"" C:\Program Files\Vendor\svc.exe", Root, out _));
    }
}
