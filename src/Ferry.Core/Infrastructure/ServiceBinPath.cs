using System.Collections;
using System.Diagnostics.CodeAnalysis;
using System.Text;

namespace Ferry.Core.Infrastructure;

/// <summary>
/// Reads a Windows service ImagePath from a migration package and keeps only a binary that lives in the
/// restored program folder. ImagePath is not authenticated: a crafted package can name any program,
/// walk out with "..", hide the real file behind quotes or arguments, or point at an environment variable
/// that expands outside that folder.
/// </summary>
public static class ServiceBinPath
{
    private static readonly string[] BinaryExtensions = [".exe", ".com", ".bat", ".cmd", ".scr"];

    /// <summary>
    /// True when <paramref name="imagePath"/> names an executable inside <paramref name="installRoot"/>.
    /// <paramref name="binPath"/> is the ImagePath to register: the executable is quoted and canonical,
    /// and any arguments from the original value are kept.
    /// </summary>
    public static bool TryContainedBinPath(string? imagePath, string? installRoot,
        [NotNullWhen(true)] out string? binPath)
    {
        binPath = null;
        if (string.IsNullOrWhiteSpace(imagePath) || string.IsNullOrWhiteSpace(installRoot))
            return false;
        if (HasControlCharacter(imagePath) || HasControlCharacter(installRoot))
            return false;
        if (!TryNormalizeWindowsAbsolute(installRoot, out var rootFull))
            return false;
        // A package chooses InstallLocation. The Windows directory and a drive root are not restored program folders.
        if (IsUnsafeServiceRoot(rootFull))
            return false;
        if (!TryExpandWindowsEnvironment(imagePath.Trim(), out var expanded))
            return false;
        if (!TrySplitImagePath(expanded, rootFull, out var executable, out var arguments))
            return false;
        // Undefined %VAR% in the executable could expand later to a path outside the folder. Arguments may keep '%'.
        if (executable.Contains('%'))
            return false;
        if (!TryNormalizeWindowsAbsolute(executable, out var exeFull))
            return false;
        if (!IsInsideFolder(rootFull, exeFull))
            return false;

        binPath = arguments.Length == 0 ? $"\"{exeFull}\"" : $"\"{exeFull}\" {arguments}";
        return true;
    }

    /// <summary>
    /// Expands <c>%VAR%</c> the way Windows does, including on a non-Windows test host.
    /// Undefined names stay as <c>%VAR%</c> so a later check can refuse them.
    /// </summary>
    internal static bool TryExpandWindowsEnvironment(string value, [NotNullWhen(true)] out string? expanded)
    {
        expanded = null;
        var current = value;
        for (var n = 0; n < 8; n++)
        {
            var next = ExpandOnce(current);
            if (next == current)
            {
                expanded = current;
                return true;
            }
            current = next;
        }
        return false;
    }

    private static string ExpandOnce(string value)
    {
        var builder = new StringBuilder(value.Length);
        for (var i = 0; i < value.Length; i++)
        {
            if (value[i] != '%')
            {
                builder.Append(value[i]);
                continue;
            }
            var end = value.IndexOf('%', i + 1);
            if (end < 0)
            {
                builder.Append(value[i..]);
                break;
            }
            if (end == i + 1)
            {
                builder.Append('%');
                i = end;
                continue;
            }
            var name = value[(i + 1)..end];
            var replacement = LookupEnvironment(name);
            if (replacement is null)
                builder.Append(value[i..(end + 1)]);
            else
                builder.Append(replacement);
            i = end;
        }
        return builder.ToString();
    }

    private static string? LookupEnvironment(string name)
    {
        var direct = Environment.GetEnvironmentVariable(name);
        if (direct is not null)
            return direct;
        foreach (DictionaryEntry entry in Environment.GetEnvironmentVariables())
        {
            if (entry.Key is string key && key.Equals(name, StringComparison.OrdinalIgnoreCase))
                return entry.Value as string;
        }
        return null;
    }

    /// <summary>
    /// Splits ImagePath into the executable and its arguments. Quoted paths use the closing quote.
    /// Unquoted paths take the longest <c>.exe</c> (and similar) prefix whose file is inside the program folder,
    /// so <c>C:\Program Files\App\svc.exe</c> is not read as <c>C:\Program.exe</c>.
    /// </summary>
    private static bool TrySplitImagePath(string imagePath, string rootFull, out string executable, out string arguments)
    {
        executable = "";
        arguments = "";
        if (imagePath.Length == 0)
            return false;

        if (imagePath[0] == '"')
        {
            var close = imagePath.IndexOf('"', 1);
            if (close <= 1)
                return false;
            executable = imagePath[1..close];
            arguments = imagePath[(close + 1)..].Trim();
            return executable.Length > 0 && !executable.Contains('"');
        }

        string? best = null;
        var bestEnd = -1;
        foreach (var ext in BinaryExtensions)
        {
            var start = 0;
            while (start < imagePath.Length)
            {
                var at = imagePath.IndexOf(ext, start, StringComparison.OrdinalIgnoreCase);
                if (at < 0)
                    break;
                var end = at + ext.Length;
                if (end == imagePath.Length || char.IsWhiteSpace(imagePath[end]))
                {
                    var candidate = imagePath[..end];
                    // The file name itself has no spaces; a space here means the match ran into the arguments
                    // (for example "--server example.com"). Directory names may still contain spaces.
                    if (LastSegmentHasNoWhitespace(candidate) &&
                        TryNormalizeWindowsAbsolute(candidate, out var full) && IsInsideFolder(rootFull, full) &&
                        (best is null || candidate.Length > best.Length))
                    {
                        best = candidate;
                        bestEnd = end;
                    }
                }
                start = at + 1;
            }
        }

        if (best is not null)
        {
            executable = best;
            arguments = imagePath[bestEnd..].Trim();
            return true;
        }

        // No extension: only a single token can be the executable. Spaces would be ambiguous.
        if (imagePath.IndexOfAny([' ', '\t']) >= 0)
            return false;
        executable = imagePath;
        return true;
    }

    /// <summary>
    /// Canonical Windows absolute path: drive letter, backslashes, "." and ".." resolved.
    /// False for relative paths, UNC paths, and ".." that walks off the drive.
    /// </summary>
    internal static bool TryNormalizeWindowsAbsolute(string path, [NotNullWhen(true)] out string? full)
    {
        full = null;
        path = path.Trim().Replace('/', '\\');
        if (path.StartsWith(@"\\?\", StringComparison.Ordinal))
            path = path[4..];
        if (path.Length < 3 || !char.IsAsciiLetter(path[0]) || path[1] != ':' || path[2] != '\\')
            return false;

        var parts = new List<string>();
        foreach (var segment in path[3..].Split('\\', StringSplitOptions.RemoveEmptyEntries))
        {
            if (segment == ".")
                continue;
            if (segment == "..")
            {
                if (parts.Count == 0)
                    return false;
                parts.RemoveAt(parts.Count - 1);
                continue;
            }
            if (segment.IndexOfAny([':', '*', '?', '"', '<', '>', '|']) >= 0)
                return false;
            parts.Add(segment);
        }

        full = char.ToUpperInvariant(path[0]) + @":\" + string.Join('\\', parts);
        return true;
    }

    /// <summary>True when the last '\'-separated segment has no space or tab, so it can be a file name.</summary>
    private static bool LastSegmentHasNoWhitespace(string path)
    {
        var slash = path.LastIndexOfAny(['\\', '/']);
        var segment = slash < 0 ? path : path[(slash + 1)..];
        return segment.Length > 0 && segment.IndexOfAny([' ', '\t']) < 0;
    }

    /// <summary>
    /// Drive roots and the Windows directory are not folders a copied program is restored into.
    /// A package that names them could otherwise register a system binary that was already on the PC.
    /// </summary>
    private static bool IsUnsafeServiceRoot(string rootFull)
    {
        rootFull = rootFull.TrimEnd('\\');
        if (rootFull.Length <= 2)
            return true;
        if (rootFull.Length < 3 || rootFull[1] != ':')
            return true;
        var rest = rootFull[3..];
        return rest.Equals("Windows", StringComparison.OrdinalIgnoreCase) ||
               rest.StartsWith(@"Windows\", StringComparison.OrdinalIgnoreCase);
    }

    /// <summary>True when <paramref name="candidateFull"/> is a file or folder strictly inside <paramref name="rootFull"/>.</summary>
    private static bool IsInsideFolder(string rootFull, string candidateFull)
    {
        rootFull = rootFull.TrimEnd('\\');
        candidateFull = candidateFull.TrimEnd('\\');
        if (rootFull.Length < 3 || candidateFull.Length <= rootFull.Length)
            return false;
        return candidateFull.StartsWith(rootFull + "\\", StringComparison.OrdinalIgnoreCase);
    }

    private static bool HasControlCharacter(string value)
    {
        foreach (var c in value)
        {
            if (char.IsControl(c))
                return true;
        }
        return false;
    }
}
