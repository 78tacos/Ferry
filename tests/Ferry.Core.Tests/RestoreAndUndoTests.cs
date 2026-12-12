using System.Text;
using Ferry.Core.Engine;
using Ferry.Core.Infrastructure;
using Ferry.Core.Model;
using Ferry.Core.Packaging;
using Ferry.Core.Rollback;
using Microsoft.Win32;

namespace Ferry.Core.Tests;

public sealed class RestoreAndUndoTests : IDisposable
{
    private static readonly DateTime OldTime = new(2023, 1, 1, 12, 0, 0, DateTimeKind.Utc);
    private static readonly DateTime NewTime = new(2026, 1, 1, 12, 0, 0, DateTimeKind.Utc);

    private readonly string folder = TestEnvironment.NewFolder("restore");
    private readonly List<IAsyncDisposable> readers = [];
    private readonly HiveCache hives = new(writable: true);

    public void Dispose()
    {
        foreach (var reader in readers)
            reader.DisposeAsync().AsTask().GetAwaiter().GetResult();
        hives.Dispose();
    }

    private (RestoreContext Context, RollbackJournal Journal, ResultSet Results, InventoryItem Item) Context(ConflictPolicy policy, bool dryRun = false)
    {
        var inventory = new Inventory { Machine = new MachineInfo { ComputerName = "OLDPC" } };
        var item = new InventoryItem { Id = "test:1", MigratorId = "test", Name = "Test item" };
        var journal = RollbackJournal.Create("OLDPC", ["tester"]);
        var results = new ResultSet();
        var context = new RestoreContext(inventory, new Selection(), new RestoreOptions { Conflicts = policy, DryRun = dryRun },
            new MachineInfo(), [], hives, dryRun ? NullJournal.Instance : journal, results, (_, _) => { });
        return (context, journal, results, item);
    }

    /// <summary>A package entry carrying <paramref name="content"/>, as the restore side sees it.</summary>
    private async Task<PackageEntry> Entry(string content, DateTime modified)
    {
        var bytes = Encoding.UTF8.GetBytes(content);
        var ms = new MemoryStream();
        await using (var writer = await PackageWriter.CreateAsync(ms, new PackageHeader(), null, default))
        {
            await writer.WriteFileAsync("test/file.txt", "test:1", new MemoryStream(bytes), new FileMeta(FileAttributes.Normal, modified, modified, bytes.Length));
            await writer.CompleteAsync();
        }
        ms.Position = 0;
        var reader = await PackageReader.OpenAsync(ms, null, ownsInput: true, default);
        readers.Add(reader);
        return (await reader.ReadNextAsync(default))!;
    }

    private string Existing(string name, string content, DateTime modified)
    {
        var path = Path.Combine(folder, name);
        Directory.CreateDirectory(Path.GetDirectoryName(path)!);
        File.WriteAllText(path, content);
        File.SetLastWriteTimeUtc(path, modified);
        return path;
    }

    [Fact]
    public async Task NewFilesAreWrittenWithTheirTimestampsAndUndoRemovesThem()
    {
        var (context, journal, results, item) = Context(ConflictPolicy.KeepBoth);
        var target = Path.Combine(folder, @"deep\new\file.txt");
        var outcome = await context.Files.RestoreAsync(await Entry("hello", OldTime), item, target, default);

        Assert.Equal(FileOutcome.Written, outcome);
        Assert.Equal("hello", File.ReadAllText(target));
        Assert.Equal(OldTime, File.GetLastWriteTimeUtc(target));
        Assert.Equal(1, results.For(item).FilesDone);

        journal.Complete(UndoStatus.Completed);
        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default);
        Assert.False(report.HasFailures);
        Assert.False(File.Exists(target));
        Assert.False(Directory.Exists(Path.Combine(folder, "deep")));
        Assert.Equal(UndoStatus.Undone, UndoEngine.Find(journal.Id)!.Status);
    }

    [Fact]
    public async Task AFailedCreateDoesNotLetUndoDeleteAFilePlantedLater()
    {
        // The create is journaled before the write. A directory already at the path fails that write, the
        // partial is removed, and a file placed there afterwards is not one the migration kept.
        var (context, journal, results, item) = Context(ConflictPolicy.KeepBoth);
        var target = Path.Combine(folder, "created-then-removed.txt");
        Directory.CreateDirectory(target);

        var outcome = await context.Files.RestoreAsync(await Entry("migrated", OldTime), item, target, default);

        Assert.Equal(FileOutcome.Failed, outcome);
        Assert.Equal(1, results.For(item).FilesFailed);
        if (Directory.Exists(target))
            Directory.Delete(target);
        else if (File.Exists(target))
            File.Delete(target);
        await File.WriteAllTextAsync(target, "planted after the failed restore");

        journal.Complete(UndoStatus.Completed);
        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default, platformServices: false);

        Assert.False(report.HasFailures);
        Assert.Equal("planted after the failed restore", await File.ReadAllTextAsync(target));
    }

    [Fact]
    public async Task KeepBothSavesAlongsideAndDoesNotPileUpOnRerun()
    {
        var existing = Existing("report.docx", "mine", NewTime);
        var (context, _, _, item) = Context(ConflictPolicy.KeepBoth);

        Assert.Equal(FileOutcome.KeptBoth, await context.Files.RestoreAsync(await Entry("theirs", OldTime), item, existing, default));
        Assert.Equal("mine", File.ReadAllText(existing));
        Assert.Equal("theirs", File.ReadAllText(Path.Combine(folder, "report (from OLDPC).docx")));

        Assert.Equal(FileOutcome.SkippedIdentical, await context.Files.RestoreAsync(await Entry("theirs", OldTime), item, existing, default));
        Assert.False(File.Exists(Path.Combine(folder, "report (from OLDPC 2).docx")));
    }

    [Fact]
    public async Task CrossVolumeFileReplaceCopiesTheOriginalAndUndoRestoresIt()
    {
        var existing = Existing("xvol-settings.ini", "original", NewTime);
        var (context, journal, _, item) = Context(ConflictPolicy.Overwrite);
        journal.UseCrossVolumeCopy((source, destination) =>
        {
            Assert.Equal("original", File.ReadAllText(source));
            Assert.False(File.Exists(destination));
        });

        Assert.Equal(FileOutcome.Replaced, await context.Files.RestoreAsync(await Entry("migrated", OldTime), item, existing, default));
        Assert.Equal("migrated", File.ReadAllText(existing));
        var backup = Directory.EnumerateFiles(Path.Combine(journal.Directory, "backup")).Single();
        Assert.Equal("original", File.ReadAllText(backup));

        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default, platformServices: false);
        Assert.False(report.HasFailures);
        Assert.Equal("original", File.ReadAllText(existing));
        Assert.False(File.Exists(backup));
    }

    [Fact]
    public async Task CrossVolumeDirectoryReplaceCopiesTheOriginalAndUndoRestoresIt()
    {
        var dir = Path.Combine(folder, "xvol-profile");
        Directory.CreateDirectory(Path.Combine(dir, "Local"));
        await File.WriteAllTextAsync(Path.Combine(dir, "Preferences"), "original");
        await File.WriteAllTextAsync(Path.Combine(dir, "Local", "Cookies"), "session");

        var journal = RollbackJournal.Create("OLDPC", []);
        var copied = new List<string>();
        journal.UseCrossVolumeCopy((source, _) =>
        {
            Assert.True(File.Exists(source));
            copied.Add(source);
        });
        journal.BackupDirectory(dir);

        Assert.False(Directory.Exists(dir));
        Assert.Equal(2, copied.Count);
        var saved = Directory.EnumerateDirectories(Path.Combine(journal.Directory, "backup")).Single();
        Assert.False(File.Exists(RollbackJournal.IncompleteBackupMarker(saved)));
        Assert.Equal("original", await File.ReadAllTextAsync(Path.Combine(saved, "Preferences")));
        Assert.Equal("session", await File.ReadAllTextAsync(Path.Combine(saved, "Local", "Cookies")));

        Directory.CreateDirectory(dir);
        await File.WriteAllTextAsync(Path.Combine(dir, "Preferences"), "migrated");
        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default, platformServices: false);
        Assert.False(report.HasFailures);
        Assert.Equal("original", await File.ReadAllTextAsync(Path.Combine(dir, "Preferences")));
        Assert.Equal("session", await File.ReadAllTextAsync(Path.Combine(dir, "Local", "Cookies")));
        Assert.False(Directory.Exists(saved));
    }

    [Fact]
    public async Task OverwriteBacksUpTheOriginalForUndo()
    {
        var existing = Existing("settings.ini", "original", NewTime);
        var (context, journal, _, item) = Context(ConflictPolicy.Overwrite);

        Assert.Equal(FileOutcome.Replaced, await context.Files.RestoreAsync(await Entry("migrated", OldTime), item, existing, default));
        Assert.Equal("migrated", File.ReadAllText(existing));

        journal.Dispose();
        await UndoEngine.UndoAsync(journal.Id, null, default);
        Assert.Equal("original", File.ReadAllText(existing));
    }

    [Theory]
    [InlineData(ConflictPolicy.OverwriteIfNewer, "2026", FileOutcome.Replaced, "incoming")]
    [InlineData(ConflictPolicy.OverwriteIfNewer, "2023", FileOutcome.SkippedExisting, "current")]
    [InlineData(ConflictPolicy.Skip, "2026", FileOutcome.SkippedExisting, "current")]
    public async Task ConflictPoliciesDecideWhoWins(ConflictPolicy policy, string incomingYear, FileOutcome expected, string winner)
    {
        var existing = Existing($"c-{policy}-{incomingYear}.txt", "current", new DateTime(2024, 6, 1, 0, 0, 0, DateTimeKind.Utc));
        var (context, _, _, item) = Context(policy);
        var incomingTime = incomingYear == "2026" ? NewTime : OldTime;
        Assert.Equal(expected, await context.Files.RestoreAsync(await Entry("incoming", incomingTime), item, existing, default));
        Assert.Equal(winner, File.ReadAllText(existing));
    }

    [Fact]
    public async Task IdenticalFilesAreSkipped()
    {
        var existing = Existing("same.txt", "same", OldTime);
        var (context, _, results, item) = Context(ConflictPolicy.Overwrite);
        Assert.Equal(FileOutcome.SkippedIdentical, await context.Files.RestoreAsync(await Entry("same", OldTime), item, existing, default));
        Assert.Equal(1, results.For(item).FilesSkipped);
    }

    [Fact]
    public async Task SameSizeAndTimestampWithDifferentBytesIsOverwritten()
    {
        // Length and a timestamp within two seconds used to count as the same file, so Overwrite kept the old bytes.
        var existing = Existing("collision.txt", "aaaa", OldTime);
        Assert.InRange(Math.Abs((File.GetLastWriteTimeUtc(existing) - OldTime).TotalSeconds), 0, 2);
        var (context, _, results, item) = Context(ConflictPolicy.Overwrite);

        var outcome = await context.Files.RestoreAsync(await Entry("bbbb", OldTime), item, existing, default);

        Assert.Equal(FileOutcome.Replaced, outcome);
        Assert.Equal("bbbb", File.ReadAllText(existing));
        Assert.Equal(0, results.For(item).FilesSkipped);
        Assert.Equal(1, results.For(item).FilesDone);
    }

    [Fact]
    public async Task DryRunChangesNothing()
    {
        var (context, _, results, item) = Context(ConflictPolicy.Overwrite, dryRun: true);
        var target = Path.Combine(folder, @"dry\file.txt");
        await context.Files.RestoreAsync(await Entry("hello", OldTime), item, target, default);
        Assert.False(Directory.Exists(Path.Combine(folder, "dry")));
        Assert.Equal(1, results.For(item).FilesDone);
    }

    [Fact]
    public async Task TextSettingsGetTheNewUsersPaths()
    {
        var (context, _, _, item) = Context(ConflictPolicy.Overwrite);
        var remap = new PathRemapper().Add(@"C:\Users\old", @"C:\Users\new");
        var target = Path.Combine(folder, "config.json");
        await context.Files.RestoreAsync(await Entry(@"{""downloads"":""C:\\Users\\old\\Downloads""}", OldTime), item, target, default, remap, remapText: true);
        Assert.Equal(@"{""downloads"":""C:\\Users\\new\\Downloads""}", File.ReadAllText(target));
    }

    [Fact]
    public async Task RegistryChangesAreUndoneExactly()
    {
        var name = $"test-{Guid.NewGuid():N}";
        var root = RegistryRoot.Sandbox(name, "HKCU");
        try
        {
            using (var key = root.Key.CreateSubKey(@"App\Settings"))
                key.SetValue("Keep", "old");

            var export = new RegistryExport
            {
                Root = "HKCU",
                Path = @"App\Settings",
                Keys =
                [
                    new RegKeyData
                    {
                        Path = "",
                        Values =
                        [
                            new RegValueData { Name = "Keep", Kind = RegistryValueKind.String, S = "new" },
                            new RegValueData { Name = "Folder", Kind = RegistryValueKind.ExpandString, S = @"C:\Users\old\Data" },
                            new RegValueData { Name = "Count", Kind = RegistryValueKind.DWord, N = 42 },
                        ],
                    },
                    new RegKeyData { Path = "Sub", Values = [new RegValueData { Name = "Flag", Kind = RegistryValueKind.Binary, B = "AQID" }] },
                ],
            };
            var journal = RollbackJournal.Create("OLDPC", []);
            var result = RegistrySnapshot.Apply(root, export, journal, dryRun: false, new PathRemapper().Add(@"C:\Users\old", @"C:\Users\new"));
            Assert.Empty(result.Errors);
            using (var key = root.Key.OpenSubKey(@"App\Settings")!)
            {
                Assert.Equal("new", key.GetValue("Keep"));
                Assert.Equal(@"C:\Users\new\Data", key.GetValue("Folder", null, RegistryValueOptions.DoNotExpandEnvironmentNames));
                Assert.Equal(42, key.GetValue("Count"));
            }
            using (var sub = root.Key.OpenSubKey(@"App\Settings\Sub")!)
                Assert.Equal(new byte[] { 1, 2, 3 }, (byte[])sub.GetValue("Flag")!);

            journal.Dispose();
            var report = await UndoEngine.UndoAsync(journal.Id, null, default);
            Assert.False(report.HasFailures);
            using (var key = root.Key.OpenSubKey(@"App\Settings")!)
            {
                Assert.Equal("old", key.GetValue("Keep"));
                Assert.Null(key.GetValue("Folder"));
                Assert.Null(key.GetValue("Count"));
                Assert.Null(key.OpenSubKey("Sub"));
            }

            // A capture of what's there now round-trips through JSON.
            var captured = RegistrySnapshot.Capture(root.Key, "HKCU", "App")!;
            var copy = Json.FromBytes<RegistryExport>(Json.ToBytes(captured));
            Assert.Equal("old", copy.Keys.Single(k => k.Path == "Settings").Values.Single(v => v.Name == "Keep").S);
        }
        finally
        {
            root.Key.Dispose();
            Registry.CurrentUser.DeleteSubKeyTree($@"Software\FerrySandbox\{name}", throwOnMissingSubKey: false);
            using var sandbox = Registry.CurrentUser.OpenSubKey(@"Software\FerrySandbox");
            if (sandbox is { SubKeyCount: 0, ValueCount: 0 })
                Registry.CurrentUser.DeleteSubKey(@"Software\FerrySandbox", throwOnMissingSubKey: false);
        }
    }

    [Fact]
    public void AlternateNamesKeepTheExtension()
    {
        Assert.Equal(@"C:\x\a (from PC).txt", FileRestorer.AlternateName(@"C:\x\a.txt", "PC"));
        Assert.Equal(@"C:\x\a (from PC 3)", FileRestorer.AlternateName(@"C:\x\a", "PC", 3));
    }

    [Fact]
    public void ReplacementTempPathsAreUniqueAndKeepFerryTmpExtension()
    {
        var target = Path.Combine(folder, "settings.ini");
        var first = FileRestorer.ReplacementTempPath(target);
        var second = FileRestorer.ReplacementTempPath(target);

        Assert.NotEqual(first, second);
        Assert.NotEqual(target + ".ferrytmp", first);
        Assert.StartsWith(target + ".", first, StringComparison.Ordinal);
        Assert.EndsWith(".ferrytmp", first, StringComparison.Ordinal);
        Assert.EndsWith(".ferrytmp", second, StringComparison.Ordinal);
    }

    [Fact]
    public async Task ConcurrentBackgroundOverwritesOnSameTargetDoNotRaceOrLeaveTempFiles()
    {
        var existing = Existing("race-overwrite.bin", "original", OldTime);
        var (context, journal, results, item) = Context(ConflictPolicy.Overwrite);
        var sub = Path.Combine(folder, "sub");
        Directory.CreateDirectory(sub);
        var nonNormalized = Path.Combine(sub, "..", "race-overwrite.bin");

        const int count = 20;
        var pad = new string('x', 32 * 1024);
        for (var i = 0; i < count; i++)
        {
            var path = (i % 2 == 0) ? existing : nonNormalized;
            await context.Files.RestoreAsync(
                await Entry($"payload-{i:D2}-{pad}", NewTime.AddSeconds(i)),
                item, path, default, background: true);
        }

        await context.Files.DrainAsync();

        Assert.Equal(0, results.For(item).FilesFailed);
        Assert.Equal(count, results.For(item).FilesDone);
        Assert.StartsWith($"payload-{count - 1:D2}-", await File.ReadAllTextAsync(existing));
        Assert.Empty(Directory.EnumerateFiles(folder, "*.ferrytmp"));

        journal.Complete(UndoStatus.Completed);
        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default, platformServices: false);
        Assert.False(report.HasFailures);
        Assert.Equal("original", await File.ReadAllTextAsync(existing));
    }

    [Fact]
    public async Task ConcurrentBackgroundKeepBothOnNewTargetPreservesEveryFile()
    {
        var targetDir = Path.Combine(folder, "race-keepboth");
        var target = Path.Combine(targetDir, "note.txt");
        var (context, _, results, item) = Context(ConflictPolicy.KeepBoth);

        const int count = 16;
        var pad = new string('k', 32 * 1024);
        var expected = new HashSet<string>(StringComparer.Ordinal);
        for (var i = 0; i < count; i++)
        {
            var body = $"entry-{i:D2}-{pad}";
            expected.Add(body);
            await context.Files.RestoreAsync(
                await Entry(body, OldTime.AddSeconds(i)),
                item, target, default, background: true);
        }

        await context.Files.DrainAsync();

        Assert.Equal(0, results.For(item).FilesFailed);
        Assert.Equal(count, results.For(item).FilesDone);
        Assert.Empty(Directory.EnumerateFiles(targetDir, "*.ferrytmp"));

        var writtenFiles = Directory.EnumerateFiles(targetDir).ToList();
        Assert.Equal(count, writtenFiles.Count);
        var actual = writtenFiles.Select(File.ReadAllText).ToHashSet(StringComparer.Ordinal);
        Assert.Equal(expected, actual);
    }

    [Fact]
    public async Task ConcurrentBackgroundKeepBothDoesNotCollideWithExplicitAlternateTarget()
    {
        var targetDir = Path.Combine(folder, "race-keepboth-alt");
        var target = Path.Combine(targetDir, "doc.txt");
        var explicitAlt = FileRestorer.AlternateName(target, "OLDPC", 1);
        var (context, _, results, item) = Context(ConflictPolicy.KeepBoth);

        var pad = new string('a', 32 * 1024);
        var body1 = "first-" + pad;
        var body2 = "second-" + pad;
        var body3 = "third-" + pad;

        await context.Files.RestoreAsync(await Entry(body1, OldTime), item, target, default, background: true);
        await context.Files.RestoreAsync(await Entry(body2, OldTime.AddSeconds(1)), item, target, default, background: true);
        await context.Files.RestoreAsync(await Entry(body3, OldTime.AddSeconds(2)), item, explicitAlt, default, background: true);
        await context.Files.DrainAsync();

        Assert.Equal(0, results.For(item).FilesFailed);
        Assert.Equal(3, results.For(item).FilesDone);
        Assert.Empty(Directory.EnumerateFiles(targetDir, "*.ferrytmp"));

        var writtenFiles = Directory.EnumerateFiles(targetDir).ToList();
        Assert.Equal(3, writtenFiles.Count);
        var contents = writtenFiles.Select(File.ReadAllText).ToHashSet(StringComparer.Ordinal);
        Assert.Equal(new HashSet<string>([body1, body2, body3]), contents);
    }

    [Fact]
    public async Task ForegroundRestoreSerializesAfterInFlightBackgroundWriteOnSamePath()
    {
        var target = Path.Combine(folder, "bg-then-fg.txt");
        var (context, _, results, item) = Context(ConflictPolicy.Overwrite);
        var pad = new string('z', 32 * 1024);

        await context.Files.RestoreAsync(await Entry("background-" + pad, OldTime), item, target, default, background: true);
        var outcome = await context.Files.RestoreAsync(await Entry("foreground-" + pad, NewTime), item, target, default, background: false);
        await context.Files.DrainAsync();

        Assert.Equal(FileOutcome.Replaced, outcome);
        Assert.Equal(0, results.For(item).FilesFailed);
        Assert.Equal(2, results.For(item).FilesDone);
        Assert.StartsWith("foreground-", await File.ReadAllTextAsync(target));
        Assert.Empty(Directory.EnumerateFiles(folder, "*.ferrytmp"));
    }

    private async Task<(PackageReader Reader, PackageEntry Entry)> EntryWithBytes(byte[] bytes, long declaredLength, DateTime modified)
    {
        var ms = new MemoryStream();
        await using (var writer = await PackageWriter.CreateAsync(ms, new PackageHeader(), null, default))
        {
            await writer.WriteFileAsync("test/file.bin", "test:1", new MemoryStream(bytes), new FileMeta(FileAttributes.Normal, modified, modified, declaredLength));
            await writer.CompleteAsync();
        }
        ms.Position = 0;
        var reader = await PackageReader.OpenAsync(ms, null, ownsInput: true, default);
        return (reader, (await reader.ReadNextAsync(default))!);
    }

    private sealed class HookJournal(IChangeJournal inner) : IChangeJournal
    {
        public Action<string>? OnFileCreated { get; set; }
        public Action<string>? OnFileCreateAbandoned { get; set; }
        public Action<string>? OnBackupFile { get; set; }
        public bool SuppressAbandoned { get; set; }

        public void FileCreated(string path)
        {
            OnFileCreated?.Invoke(path);
            inner.FileCreated(path);
        }

        public void FileCreateAbandoned(string path)
        {
            OnFileCreateAbandoned?.Invoke(path);
            if (!SuppressAbandoned)
                inner.FileCreateAbandoned(path);
        }

        public void BackupFile(string path)
        {
            OnBackupFile?.Invoke(path);
            inner.BackupFile(path);
        }

        public void DirectoryCreated(string path) => inner.DirectoryCreated(path);
        public void BackupDirectory(string path) => inner.BackupDirectory(path);
        public void RegistryKeyCreated(RegLocation location) => inner.RegistryKeyCreated(location);
        public void RegistryValueChanged(RegLocation location, string name, RegistryValueKind? previousKind, object? previousValue) =>
            inner.RegistryValueChanged(location, name, previousKind, previousValue);
        public void CommandRun(string description, string undoFileName, string undoArguments) =>
            inner.CommandRun(description, undoFileName, undoArguments);
    }

    [Fact]
    public async Task CancelledSpilledRestoreCleansUpReplayTempFile()
    {
        var target = Path.Combine(folder, "spilled-cancel.bin");
        var inventory = new Inventory { Machine = new MachineInfo { ComputerName = "OLDPC" } };
        var item = new InventoryItem { Id = "test:1", MigratorId = "test", Name = "Test item" };
        var firstEntered = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var releaseFirst = new TaskCompletionSource(TaskCreationOptions.RunContinuationsAsynchronously);
        var hook = new HookJournal(NullJournal.Instance)
        {
            OnFileCreated = path =>
            {
                if (string.Equals(Path.GetFullPath(path), Path.GetFullPath(target), StringComparison.OrdinalIgnoreCase))
                {
                    firstEntered.TrySetResult();
                    releaseFirst.Task.GetAwaiter().GetResult();
                }
            }
        };
        var results = new ResultSet();
        var context = new RestoreContext(inventory, new Selection(), new RestoreOptions { Conflicts = ConflictPolicy.Overwrite },
            new MachineInfo(), [], hives, hook, results, (_, _) => { });

        var beforeReplays = Directory.EnumerateFiles(AppPaths.Temp, "replay-*").ToHashSet(StringComparer.OrdinalIgnoreCase);

        // First write runs in the background and holds the path reservation for target.
        await context.Files.RestoreAsync(await Entry("first", OldTime), item, target, default, background: true);
        await firstEntered.Task.WaitAsync(TimeSpan.FromSeconds(5));

        // Second entry claims a small header length so RestoreAsync tries TryReadInMemoryAsync,
        // which spills because the actual payload exceeds BackgroundLimit.
        var bigPayload = new byte[FileRestorer.BackgroundLimit + 4096];
        bigPayload[0] = 0x5A;
        bigPayload[^1] = 0xA5;
        var (reader, spilledEntry) = await EntryWithBytes(bigPayload, declaredLength: 64, NewTime);
        readers.Add(reader);

        using var cts = new CancellationTokenSource();
        var secondTask = context.Files.RestoreAsync(spilledEntry, item, target, cts.Token, background: true);

        // Wait until TryReadInMemoryAsync has finished spilling and RestoreAsync is parked on the path queue.
        string? spilledFile = null;
        var deadline = DateTime.UtcNow.AddSeconds(10);
        while (DateTime.UtcNow < deadline)
        {
            spilledFile = Directory.EnumerateFiles(AppPaths.Temp, "replay-*")
                .FirstOrDefault(p => !beforeReplays.Contains(p));
            if (spilledFile is not null)
                break;
            await Task.Delay(20);
        }
        Assert.NotNull(spilledFile);

        // Cancel before WriteAsync runs, then release the first write so the path wait completes.
        cts.Cancel();
        releaseFirst.TrySetResult();

        await Assert.ThrowsAnyAsync<OperationCanceledException>(() => secondTask);
        await context.Files.DrainAsync();

        Assert.False(File.Exists(spilledFile), "Spilled replay temp file should be deleted when RestoreAsync cancels before WriteAsync.");
    }

    [Fact]
    public async Task DisposingPackageReaderCleansUpUnusedSpilledReplayFile()
    {
        var payload = new byte[1024];
        var (reader, entry) = await EntryWithBytes(payload, declaredLength: 16, OldTime);
        var beforeReplays = Directory.EnumerateFiles(AppPaths.Temp, "replay-*").ToHashSet(StringComparer.OrdinalIgnoreCase);

        var inMemory = await entry.TryReadInMemoryAsync(16, default);
        Assert.Null(inMemory);

        var spilledFile = Directory.EnumerateFiles(AppPaths.Temp, "replay-*")
            .Single(p => !beforeReplays.Contains(p));
        Assert.True(File.Exists(spilledFile));

        await reader.DisposeAsync();
        Assert.False(File.Exists(spilledFile));
    }

    [Fact]
    public async Task CrashBeforeReplacementMoveLeavesJournaledTempFileThatUndoRemoves()
    {
        var existing = Existing("crash-replace.ini", "original", OldTime);
        var inventory = new Inventory { Machine = new MachineInfo { ComputerName = "OLDPC" } };
        var item = new InventoryItem { Id = "test:1", MigratorId = "test", Name = "Test item" };
        var journal = RollbackJournal.Create("OLDPC", ["tester"]);
        string? tempPath = null;
        byte[]? tempBytes = null;
        var hook = new HookJournal(journal)
        {
            // Simulate a hard crash after writing the replacement temp file: no compensating abandon is written.
            SuppressAbandoned = true,
            OnFileCreated = path =>
            {
                if (path.EndsWith(".ferrytmp", StringComparison.OrdinalIgnoreCase))
                    tempPath = path;
            },
            OnBackupFile = _ =>
            {
                Assert.NotNull(tempPath);
                Assert.True(File.Exists(tempPath));
                tempBytes = File.ReadAllBytes(tempPath!);
                throw new IOException("Simulated crash before File.Move");
            }
        };
        var results = new ResultSet();
        var context = new RestoreContext(inventory, new Selection(), new RestoreOptions { Conflicts = ConflictPolicy.Overwrite },
            new MachineInfo(), [], hives, hook, results, (_, _) => { });

        var outcome = await context.Files.RestoreAsync(await Entry("migrated-replacement", NewTime), item, existing, default);
        Assert.Equal(FileOutcome.Failed, outcome);
        Assert.NotNull(tempPath);
        Assert.NotNull(tempBytes);

        // Recreate the partial temp file to match a process crash where finally never ran.
        await File.WriteAllBytesAsync(tempPath!, tempBytes!);
        Assert.True(File.Exists(tempPath));
        Assert.Equal("original", await File.ReadAllTextAsync(existing));

        journal.Dispose();
        var report = await UndoEngine.UndoAsync(journal.Id, null, default, platformServices: false);

        Assert.False(report.HasFailures);
        Assert.False(File.Exists(tempPath), "Undo should remove the journaled replacement .ferrytmp file left by a crash.");
        Assert.Empty(Directory.EnumerateFiles(folder, "*.ferrytmp"));
        Assert.Equal("original", await File.ReadAllTextAsync(existing));
    }
}
