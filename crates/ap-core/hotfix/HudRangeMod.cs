using System;
using System.Collections.Generic;
using UnityEngine;

namespace ApPatcher.KiboHud
{
    /// Extends the game's special-Kibo screen hint to the configured range, and draws a replacement
    /// hint for known special Kibo the game's own HUD is not showing.
    internal sealed class HudRangeMod : HudMod
    {
        private const float NativeInterval = 1f;
        private const float ScanInterval = 0.9f;
        private const float DrawInterval = 0.08f;
        /// The head icon range is 10 m; anything this large was written by another mod.
        private const float BrokenDistanceSqr = 1e10f;
        private const float DefaultHeadDistanceSqr = 100f;
        /// Map records store positions in hundredths of a meter.
        private const float PositionUnits = 100f;

        private static readonly string[] labels =
        {
            null, "Color Kibo", "Shiny Kibo", "Shiny Color Kibo", "Star Kibo", "Shiny Star Kibo"
        };

        private static readonly GameValue outerDistance = new GameValue("m_MainScreenOuterDistanceSqr");
        private static readonly GameValue headDistance = new GameValue("m_MainScreenHudDistanceSqr");
        private static readonly GameValue hudTargets = new GameValue("m_MainScreenTipsTargets");
        private static readonly GameValue hudState = new GameValue("State");
        private static readonly GameValue hudWorldMapId = new GameValue("WorldMapId");
        private static readonly GameValue specialMonsters = new GameValue("specialMonsters");
        private static readonly GameMethod isExpired = new GameMethod("IsSpecialMonsterExpired");
        private static readonly GameValue specialType = new GameValue("specialType");
        private static readonly GameValue mapId = new GameValue("mapId");
        private static readonly GameValue objId = new GameValue("objId");
        private static readonly GameValue pos = new GameValue("pos");
        private static readonly GameValue posX = new GameValue("x");
        private static readonly GameValue posY = new GameValue("y");
        private static readonly GameValue posZ = new GameValue("z");

        private sealed class Target
        {
            internal string Label;
            internal Vector3 Position;
        }

        private readonly int meters;
        private readonly Overlay overlay;
        private readonly Color textColor = new Color(0.62f, 0.91f, 1f, 1f);

        private List<Target> targets = new List<Target>();
        private float nativeClock = NativeInterval;
        private float scanClock = ScanInterval;
        private float drawClock;
        private int lastSceneId;

        internal HudRangeMod(int meters)
        {
            this.meters = meters;
            LabelLayout layout = new LabelLayout();
            layout.InsetLeft = 180f;
            layout.InsetRight = 180f;
            layout.InsetY = 48f;
            layout.OffsetY = 22f;
            layout.StackInsetY = 48f;
            layout.StackGap = 27f;
            layout.StackWidth = 160f;
            layout.StackSteps = 4;
            layout.Width = 188f;
            layout.Height = 40f;
            layout.FontSize = 21;
            layout.Alignment = Ui.AlignMiddleCenter;
            overlay = new Overlay(
                "ApPatcher_SpecialKiboHud", 29790, layout, new Color(0.03f, 0.07f, 0.11f, 0.95f), 1.5f);
        }

        internal override string Name
        {
            get { return "hud_range"; }
        }

        internal override void Reset()
        {
            targets = new List<Target>();
            lastSceneId = 0;
            overlay.Destroy();
        }

        internal override void Tick(WorldView world, float dt)
        {
            // The native range is a plain field, so it is kept up to date behind menus too.
            nativeClock += dt;
            if (nativeClock >= NativeInterval)
            {
                nativeClock = 0f;
                if (world.Ready)
                {
                    PatchNativeRange(world);
                }
            }

            scanClock += dt;
            drawClock += dt;
            bool drawDue = drawClock >= DrawInterval;
            // While labels may be up, check every frame so they never outlive their page or scene.
            if (!drawDue && targets.Count == 0)
            {
                return;
            }
            if (drawDue)
            {
                drawClock = 0f;
            }
            WorldState state = world.State;
            if (state != WorldState.Ready || lastSceneId != world.SceneId)
            {
                overlay.Hide();
                targets = new List<Target>();
                scanClock = ScanInterval;
                if (state != WorldState.Ready)
                {
                    return;
                }
                lastSceneId = world.SceneId;
            }
            if (!drawDue)
            {
                return;
            }
            if (scanClock >= ScanInterval)
            {
                scanClock = 0f;
                targets = Scan(world);
            }
            Draw(world);
        }

        private void PatchNativeRange(WorldView world)
        {
            object manager = world.SpecialMonsterHud;
            if (manager == null)
            {
                return;
            }
            float wanted = (float)((double)meters * meters);
            if ((float)outerDistance.Get(manager) != wanted)
            {
                outerDistance.SetField(manager, wanted);
            }
            bool verified = (float)outerDistance.Get(manager) == wanted;
            HudLog.Write("hud_range.native", (verified ? "range set to " : "range not accepted: ") + meters.ToString() + " m");
            if ((float)headDistance.Get(manager) > BrokenDistanceSqr)
            {
                headDistance.SetField(manager, DefaultHeadDistanceSqr);
                HudLog.Write("hud_range.head", "head icon range restored");
            }
        }

        private static List<Target> Scan(WorldView world)
        {
            List<Target> found = new List<Target>();
            object store = world.Store("Lens.Gameplay.UI.MapStore");
            object records = store == null ? null : specialMonsters.Get(store);
            int total = records == null ? 0 : Collection.Count(records);
            if (total == 0)
            {
                return found;
            }
            Dictionary<int, object> skip = ShownByGame(world);
            int native = skip.Count;
            for (int i = 0; i < total; i++)
            {
                object record = Collection.At(records, i);
                int kind = Game.ToInt(specialType.Get(record));
                if (kind < 1 || kind >= labels.Length || Game.ToInt(mapId.Get(record)) != world.SceneId
                    || Game.IsTrue(isExpired.CallStatic(store.GetType(), record)))
                {
                    continue;
                }
                int id = Game.ToInt(objId.Get(record));
                object stored = pos.Get(record);
                if (id <= 0 || stored == null || skip.ContainsKey(id))
                {
                    continue;
                }
                Vector3 position = new Vector3(
                    Game.ToInt(posX.Get(stored)) / PositionUnits,
                    Game.ToInt(posY.Get(stored)) / PositionUnits,
                    Game.ToInt(posZ.Get(stored)) / PositionUnits);
                if (position.x == 0f && position.y == 0f && position.z == 0f)
                {
                    continue;
                }
                skip[id] = null;
                Target target = new Target();
                target.Label = labels[kind];
                target.Position = position;
                found.Add(target);
            }
            HudLog.Write("hud_range.scan", "records=" + total.ToString() + " native=" + native.ToString()
                + " fallback=" + found.Count.ToString());
            return found;
        }

        /// Ids the game's own HUD currently shows, as a screen hint (1) or a head icon (2).
        private static Dictionary<int, object> ShownByGame(WorldView world)
        {
            Dictionary<int, object> shown = new Dictionary<int, object>();
            object manager = world.SpecialMonsterHud;
            object active = manager == null ? null : hudTargets.Get(manager);
            if (active == null)
            {
                return shown;
            }
            Cursor cursor = Collection.Values(active);
            while (cursor.MoveNext())
            {
                object target = cursor.Current;
                int state = Game.ToInt(hudState.Get(target));
                if (state == 1 || state == 2)
                {
                    shown[Game.ToInt(hudWorldMapId.Get(target))] = null;
                }
            }
            return shown;
        }

        private void Draw(WorldView world)
        {
            if (targets.Count == 0 || !overlay.BeginDraw())
            {
                overlay.Hide();
                return;
            }
            Vector3 player = world.PlayerPosition;
            for (int i = 0; i < targets.Count; i++)
            {
                Target target = targets[i];
                double distance = Distance.Between(player, target.Position);
                float x;
                float y;
                string arrow;
                if (distance > meters || !overlay.Project(target.Position, out x, out y, out arrow))
                {
                    continue;
                }
                string text = arrow + target.Label + " " + Distance.Label(distance) + " m";
                overlay.Draw(i, x, y, text).SetTextColor(textColor);
            }
            overlay.EndDraw();
        }
    }
}
