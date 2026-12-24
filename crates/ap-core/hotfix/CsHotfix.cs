using System;
using System.IO;
using System.Reflection;
using UnityEngine;

[assembly: AssemblyVersion("0.0.0.0")]

/// Single-method shim named by hotfix_manifest.xml.
///
/// The game loads Assembly-CSharp.dll through HybridCLR.RuntimeApi.HotfixAssembly, which only
/// replaces existing AOT methods and rejects calls to new MethodDefs in the same image. Keeping
/// this assembly to one static method with zero internal calls lets it load ApPatcher.KiboHud.dll
/// as a full interpreted assembly via Assembly.Load(byte[]) instead.
public static class CsHotfix
{
    public static void ApplyHotfix2()
    {
        try
        {
            string dir = Path.Combine(
                Path.Combine(
                    Path.Combine(Application.persistentDataPath, "CodeRes"),
                    "HybridCLR"),
                "HotfixDlls");
            string dllPath = Path.Combine(dir, "ApPatcher.KiboHud.dll");
            if (!File.Exists(dllPath))
            {
                Debug.Log("[ap-kibo-hud] loader failed: missing file " + dllPath);
                return;
            }
            Assembly runtime = null;
            Assembly[] loaded = AppDomain.CurrentDomain.GetAssemblies();
            for (int i = 0; i < loaded.Length; i++)
            {
                if (loaded[i].GetName().Name == "ApPatcher.KiboHud")
                {
                    runtime = loaded[i];
                    break;
                }
            }
            if (runtime == null)
            {
                runtime = Assembly.Load(File.ReadAllBytes(dllPath));
            }
            Type entry = runtime.GetType("ApPatcher.KiboHud.HudRuntime", false);
            if (entry == null)
            {
                Debug.Log("[ap-kibo-hud] loader failed: missing type ApPatcher.KiboHud.HudRuntime");
                return;
            }
            MethodInfo start = entry.GetMethod(
                "Start",
                BindingFlags.Public | BindingFlags.NonPublic | BindingFlags.Static);
            if (start == null)
            {
                Debug.Log("[ap-kibo-hud] loader failed: missing method ApPatcher.KiboHud.HudRuntime.Start");
                return;
            }
            start.Invoke(null, null);
        }
        catch (Exception error)
        {
            Debug.Log("[ap-kibo-hud] loader failed: " + error.ToString());
        }
    }
}
