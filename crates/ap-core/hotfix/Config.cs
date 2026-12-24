using System;
using System.Collections.Generic;
using System.Globalization;
using System.IO;
using System.Text;

namespace ApPatcher.KiboHud
{
    /// Settings written by the patcher next to this assembly. Anything missing or unreadable leaves
    /// every mod disabled.
    internal sealed class HudConfig
    {
        internal const string FileName = "ap-kibo-hud.json";

        internal bool HudRange;
        internal int HudRangeMeters = 5000;
        internal bool CaptureBook;
        internal int CaptureBookMeters = 1500;
        internal bool EggHud;
        internal int EggHudMeters = 5000;
        internal bool DebugLog;

        internal static HudConfig Load(string persistentDataPath)
        {
            string path = Path.Combine(persistentDataPath, "CodeRes");
            path = Path.Combine(path, "HybridCLR");
            path = Path.Combine(path, "HotfixDlls");
            path = Path.Combine(path, FileName);
            if (!File.Exists(path))
            {
                HudLog.Error("config", "missing file " + path);
                return new HudConfig();
            }
            return Parse(File.ReadAllText(path));
        }

        internal static HudConfig Parse(string json)
        {
            Dictionary<string, object> values = FlatJson.Parse(json);
            HudConfig config = new HudConfig();
            config.HudRange = Flag(values, "hud_range");
            config.HudRangeMeters = Meters(values, "hud_range_m", 5000, 50000);
            config.CaptureBook = Flag(values, "capture_book");
            config.CaptureBookMeters = Meters(values, "capture_book_range_m", 1500, 6000);
            config.EggHud = Flag(values, "egg_hud");
            config.EggHudMeters = Meters(values, "egg_hud_range_m", 5000, 50000);
            config.DebugLog = Flag(values, "debug_log");
            return config;
        }

        private static bool Flag(Dictionary<string, object> values, string key)
        {
            object value;
            return values.TryGetValue(key, out value) && value is bool && (bool)value;
        }

        private static int Meters(Dictionary<string, object> values, string key, int fallback, int max)
        {
            object value;
            if (!values.TryGetValue(key, out value) || !(value is double))
            {
                return fallback;
            }
            return (int)Math.Max(50.0, Math.Min((double)max, (double)value));
        }
    }

    /// Parser for one JSON object whose values are strings, numbers, booleans, or null.
    internal sealed class FlatJson
    {
        private readonly string text;
        private int at;

        private FlatJson(string text)
        {
            this.text = text;
        }

        internal static Dictionary<string, object> Parse(string json)
        {
            FlatJson parser = new FlatJson(json);
            Dictionary<string, object> result = parser.ReadObject();
            parser.SkipSpace();
            if (parser.at != json.Length)
            {
                throw parser.Error("trailing data");
            }
            return result;
        }

        private Dictionary<string, object> ReadObject()
        {
            Dictionary<string, object> result = new Dictionary<string, object>();
            Expect('{');
            if (Peek() == '}')
            {
                at++;
                return result;
            }
            while (true)
            {
                string key = ReadString();
                Expect(':');
                result[key] = ReadScalar();
                char next = Peek();
                at++;
                if (next == '}')
                {
                    return result;
                }
                if (next != ',')
                {
                    throw Error("expected ',' or '}'");
                }
            }
        }

        private object ReadScalar()
        {
            char first = Peek();
            if (first == '"')
            {
                return ReadString();
            }
            int start = at;
            while (at < text.Length && ",} \t\r\n".IndexOf(text[at]) < 0)
            {
                at++;
            }
            string token = text.Substring(start, at - start);
            if (token == "true")
            {
                return true;
            }
            if (token == "false")
            {
                return false;
            }
            if (token == "null")
            {
                return null;
            }
            double number;
            if (!double.TryParse(token, NumberStyles.Float, CultureInfo.InvariantCulture, out number))
            {
                throw Error("unsupported value '" + token + "'");
            }
            return number;
        }

        private string ReadString()
        {
            Expect('"');
            StringBuilder result = new StringBuilder();
            while (true)
            {
                char c = Next();
                if (c == '"')
                {
                    return result.ToString();
                }
                if (c != '\\')
                {
                    result.Append(c);
                    continue;
                }
                c = Next();
                if (c == 'u')
                {
                    if (at + 4 > text.Length)
                    {
                        throw Error("truncated escape");
                    }
                    result.Append((char)Convert.ToInt32(text.Substring(at, 4), 16));
                    at += 4;
                    continue;
                }
                int escape = "\"\\/bfnrt".IndexOf(c);
                if (escape < 0)
                {
                    throw Error("unknown escape");
                }
                result.Append("\"\\/\b\f\n\r\t"[escape]);
            }
        }

        private char Next()
        {
            if (at >= text.Length)
            {
                throw Error("unexpected end");
            }
            return text[at++];
        }

        private char Peek()
        {
            SkipSpace();
            if (at >= text.Length)
            {
                throw Error("unexpected end");
            }
            return text[at];
        }

        private void Expect(char expected)
        {
            if (Peek() != expected)
            {
                throw Error("expected '" + expected.ToString() + "'");
            }
            at++;
        }

        private void SkipSpace()
        {
            while (at < text.Length && " \t\r\n\ufeff".IndexOf(text[at]) >= 0)
            {
                at++;
            }
        }

        private Exception Error(string message)
        {
            return new InvalidOperationException(
                "invalid " + HudConfig.FileName + ": " + message + " at offset " + at.ToString());
        }
    }
}
