using System.Globalization;

namespace Partferry.Core;

public static class ByteSize
{
    private static readonly string[] Units = ["B", "KB", "MB", "GB", "TB", "PB"];

    /// <summary>Binary units with German number formatting, e.g. "476,9 GB" (like Explorer).</summary>
    public static string Format(ulong bytes)
    {
        double v = bytes;
        var i = 0;
        while (v >= 1024 && i < Units.Length - 1)
        {
            v /= 1024;
            i++;
        }
        var format = i == 0 || v >= 100 ? "0" : "0.0";
        return v.ToString(format, CultureInfo.GetCultureInfo("de-DE")) + " " + Units[i];
    }
}
