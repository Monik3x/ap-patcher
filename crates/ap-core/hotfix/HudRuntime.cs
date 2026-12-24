using System;
using System.Collections.Generic;
using System.Reflection;
using System.Runtime.CompilerServices;
using UnityEngine;

[assembly: AssemblyVersion("0.0.0.0")]

namespace ApPatcher.KiboHud
{
    /// Loads the configuration once and drives the enabled mods from a per-frame Unity callback.
    public static class HudRuntime
    {
        private const float MaxDelta = 0.1f;
        /// Pause after a failed tick, so a mod broken by a game update does not throw every frame.
        private const float RetrySeconds = 2f;

        private sealed class Slot
        {
            internal HudMod Mod;
            internal float Cooldown;
        }

        private static readonly List<Slot> slots = new List<Slot>();
        private static WorldView world;
        private static bool started;
        private static int lastFrame = -1;

        public static void Start()
        {
            if (started)
            {
                return;
            }
            started = true;
            try
            {
                HudConfig config = HudConfig.Load(Application.persistentDataPath);
                HudLog.Enabled = config.DebugLog;
                world = new WorldView();
                slots.Clear();
                if (config.HudRange)
                {
                    Add(new HudRangeMod(config.HudRangeMeters));
                }
                if (config.CaptureBook)
                {
                    Add(new CaptureBookMod(config.CaptureBookMeters));
                }
                if (config.EggHud)
                {
                    Add(new EggHudMod(config.EggHudMeters));
                }
                if (slots.Count > 0)
                {
                    Subscribe();
                }
                HudLog.Write("runtime", "started mods=" + slots.Count.ToString());
            }
            catch (Exception error)
            {
                started = false;
                HudLog.Error("runtime", "start failed: " + Game.Describe(error));
            }
        }

        private static void Add(HudMod mod)
        {
            Slot slot = new Slot();
            slot.Mod = mod;
            slots.Add(slot);
        }

        private static void Subscribe()
        {
            try
            {
                SubscribeCanvas();
            }
            catch (Exception error)
            {
                HudLog.Error("runtime", "canvas callback unavailable: " + Game.Describe(error));
                SubscribeBeforeRender();
            }
        }

        // Kept out of line so a missing event surfaces as an exception in Subscribe.
        [MethodImpl(MethodImplOptions.NoInlining)]
        private static void SubscribeCanvas()
        {
            Canvas.willRenderCanvases += Tick;
        }

        private static void SubscribeBeforeRender()
        {
            MethodInfo subscribe = typeof(Application).GetMethod("add_onBeforeRender", Game.Declared);
            if (subscribe == null)
            {
                throw new InvalidOperationException("missing method: UnityEngine.Application.add_onBeforeRender");
            }
            MethodInfo tick = typeof(HudRuntime).GetMethod("Tick", Game.Declared);
            Type handlerType = subscribe.GetParameters()[0].ParameterType;
            subscribe.Invoke(null, new object[] { Delegate.CreateDelegate(handlerType, tick) });
        }

        private static void Tick()
        {
            // The callback can fire more than once while a frame rebuilds its canvases.
            int frame = Time.frameCount;
            if (frame == lastFrame)
            {
                return;
            }
            lastFrame = frame;
            float dt = Math.Min(Time.unscaledDeltaTime, MaxDelta);
            world.BeginFrame();
            for (int i = 0; i < slots.Count; i++)
            {
                Slot slot = slots[i];
                if (slot.Cooldown > 0f)
                {
                    slot.Cooldown -= dt;
                    continue;
                }
                try
                {
                    slot.Mod.Tick(world, dt);
                }
                catch (Exception error)
                {
                    slot.Cooldown = RetrySeconds;
                    HudLog.Error(slot.Mod.Name + ".error", Game.Describe(error));
                    Reset(slot.Mod);
                }
            }
        }

        private static void Reset(HudMod mod)
        {
            try
            {
                mod.Reset();
            }
            catch (Exception error)
            {
                HudLog.Error(mod.Name + ".reset", Game.Describe(error));
            }
        }
    }
}
