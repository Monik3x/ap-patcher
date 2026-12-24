using System;
using System.Collections.Generic;
using UnityEngine;

namespace ApPatcher.KiboHud
{
    internal abstract class HudMod
    {
        internal abstract string Name { get; }
        internal abstract void Tick(WorldView world, float dt);

        /// Drop every target and overlay object so the next tick starts from nothing.
        internal abstract void Reset();
    }

    /// Deduplicated log. `Write` is for debugging and off by default; `Error` always logs.
    internal static class HudLog
    {
        internal static bool Enabled;

        private static readonly Dictionary<string, string> last = new Dictionary<string, string>();
        private static readonly Dictionary<string, string> errors = new Dictionary<string, string>();

        /// Repeats a topic only when its message changes.
        internal static void Write(string topic, string message)
        {
            if (!Enabled)
            {
                return;
            }
            string previous;
            if (last.TryGetValue(topic, out previous) && previous == message)
            {
                return;
            }
            last[topic] = message;
            Debug.Log("[ap-kibo-hud] " + topic + ": " + message);
        }

        /// Logs each distinct error once per session, even before the configuration is loaded.
        internal static void Error(string topic, string message)
        {
            string line = "[ap-kibo-hud] " + topic + ": " + message;
            if (errors.ContainsKey(line))
            {
                return;
            }
            errors[line] = message;
            Debug.Log(line);
        }
    }

    internal enum WorldState
    {
        Loading,
        OutsideWorld,
        OtherPage,
        Ready
    }

    /// The game world as the mods see it, read at most once per frame.
    internal sealed class WorldView
    {
        private const string AzurWorld = "Lens.Gameplay.Modules.Azur.AzurWorld";

        private static readonly GameValue instance = new GameValue("Instance");
        private static readonly GameValue proxyCenter = new GameValue("proxyCenter");
        private static readonly GameValue inGame = new GameValue("inGame");
        private static readonly GameValue worldStarted = new GameValue("worldStarted");
        private static readonly GameValue curWorldType = new GameValue("curWorldType");
        private static readonly GameValue curWorldId = new GameValue("CurWorldId");
        private static readonly GameValue service = new GameValue("service");
        private static readonly GameValue inScene = new GameValue("inScene");
        private static readonly GameValue map = new GameValue("map");
        private static readonly GameValue isScenePrepared = new GameValue("IsScenePrepared");
        private static readonly GameValue isAnyShowing = new GameValue("IsAnyShowing");
        private static readonly GameValue worldMapMgr = new GameValue("WorldMapMgr");
        private static readonly GameValue allUnits = new GameValue("m_AllWorldMapUnits");
        private static readonly GameValue specialMonsterHud = new GameValue("SpecialMonsterHudManager");
        private static readonly GameValue playerMgr = new GameValue("playerMgr");
        private static readonly GameValue myPlayerData = new GameValue("myPlayerData");
        private static readonly GameValue controlPosition = new GameValue("mainControlPosition");
        private static readonly GameValue storeInstance = new GameValue("p_instance");
        private static readonly GameValue storeTypes = new GameValue("m_typeDict");
        private static readonly GameMethod showedTopPage = new GameMethod("GetShowedTopPage");
        private static readonly GameMethod objectsByType = new GameMethod("GetObjectsIdByType");
        private static readonly GameMethod objectsByRebornPos = new GameMethod("GetObjectsIdByTypeFromRebornPos");

        private object openWorld;
        private object stackGroup;
        private bool readyKnown;
        private bool stateKnown;
        private bool ready;
        private WorldState state;

        internal int SceneId { get; private set; }

        /// Only meaningful while `Ready` is true.
        internal object Map { get; private set; }

        internal void BeginFrame()
        {
            readyKnown = false;
            stateKnown = false;
        }

        /// A world is loaded, on whatever page and in whatever kind of map.
        internal bool Ready
        {
            get
            {
                if (!readyKnown)
                {
                    ready = ReadReady();
                    readyKnown = true;
                }
                return ready;
            }
        }

        /// Whether open-world overlays belong on screen right now.
        internal WorldState State
        {
            get
            {
                if (!stateKnown)
                {
                    state = ReadState();
                    stateKnown = true;
                }
                return state;
            }
        }

        internal Vector3 PlayerPosition
        {
            get
            {
                object player = myPlayerData.Get(playerMgr.GetStatic(World()));
                return (Vector3)controlPosition.Get(player);
            }
        }

        /// Loaded world objects by world-map id, or null.
        internal object Units
        {
            get
            {
                object manager = worldMapMgr.GetStatic(World());
                return manager == null ? null : allUnits.Get(manager);
            }
        }

        internal object SpecialMonsterHud
        {
            get { return specialMonsterHud.GetStatic(World()); }
        }

        internal static object WorldObjectType(string name)
        {
            return Game.EnumValue("Lens.Gameplay.Modules.Azur.EWorldObjectType", name);
        }

        /// Ids the current map knows for one object kind: placed in the config, or respawned
        /// dynamically. Either list may be null.
        internal object MapObjects(object kind, bool dynamicOnly)
        {
            return (dynamicOnly ? objectsByRebornPos : objectsByType).Call(Map, kind);
        }

        /// Client data store by type name, or null before the game creates it.
        internal object Store(string typeName)
        {
            object manager = storeInstance.GetStatic(Game.RequireType("Lens.Gameplay.UI.StoreManager"));
            object stores = manager == null ? null : storeTypes.Get(manager);
            return stores == null ? null : Collection.Find(stores, Game.RequireType(typeName));
        }

        private static Type World()
        {
            return Game.RequireType(AzurWorld);
        }

        private bool ReadReady()
        {
            Map = null;
            SceneId = 0;
            Type type = Game.FindType(AzurWorld);
            if (type == null)
            {
                return false;
            }
            object proxy = proxyCenter.GetStatic(type);
            object world = instance.GetStatic(type);
            if (proxy == null || world == null || !Game.IsTrue(inGame.Get(world))
                || !Game.IsTrue(worldStarted.Get(proxy)))
            {
                return false;
            }
            object scene = service.GetStatic(type);
            if (scene == null || !Game.IsTrue(inScene.Get(scene)))
            {
                return false;
            }
            Map = map.Get(scene);
            SceneId = Game.ToInt(curWorldId.Get(world));
            return Map != null && Game.IsTrue(isScenePrepared.Get(Map)) && SceneId > 0;
        }

        private WorldState ReadState()
        {
            if (!Ready)
            {
                return WorldState.Loading;
            }
            if (openWorld == null)
            {
                openWorld = Game.EnumValue("Azur.Gameplay.World.Proxy.EWorldType", "World");
                stackGroup = Game.EnumValue("Azur.Gameplay.EUIGroup", "Stack");
            }
            if (!openWorld.Equals(curWorldType.Get(proxyCenter.GetStatic(World()))))
            {
                return WorldState.OutsideWorld;
            }
            object mask = instance.GetStatic(Game.RequireType("Lens.Gameplay.UI.BlackMask.BlackMaskManager"));
            if (mask != null && Game.IsTrue(isAnyShowing.Get(mask)))
            {
                return WorldState.Loading;
            }
            object page = showedTopPage.CallStatic(Game.RequireType("Azur.Gameplay.UI.UIManager"), stackGroup);
            return page != null && page.GetType().FullName == "Lens.Gameplay.UI.PageMainCity"
                ? WorldState.Ready
                : WorldState.OtherPage;
        }
    }

    internal static class Distance
    {
        internal static double Between(Vector3 a, Vector3 b)
        {
            double x = (double)a.x - b.x;
            double y = (double)a.y - b.y;
            double z = (double)a.z - b.z;
            return Math.Sqrt(x * x + y * y + z * z);
        }

        internal static string Label(double meters)
        {
            return ((int)Math.Floor(meters + 0.5)).ToString();
        }

        /// The game reports the origin for objects whose position it does not know yet.
        internal static bool IsUsable(Vector3 position)
        {
            return Game.IsFinite(position.x) && Game.IsFinite(position.y) && Game.IsFinite(position.z)
                && (position.x != 0f || position.y != 0f || position.z != 0f);
        }
    }

    /// Where one overlay puts its labels. All distances are pixels at 1080p.
    internal sealed class LabelLayout
    {
        internal float InsetLeft;
        internal float InsetRight;
        internal float InsetY;
        /// Label offset from the projected target; positive is up.
        internal float OffsetY;
        internal float StackInsetY;
        internal float StackGap;
        internal float StackWidth;
        internal int StackSteps;
        internal float Width;
        internal float Height;
        internal int FontSize;
        internal int Alignment;
        internal float IconSize;
        internal float IconX;
    }

    /// One on-screen label, optionally with an icon left of its text. Setters skip unchanged values.
    internal sealed class Marker
    {
        internal readonly GameObject Root;
        internal readonly RectTransform Rect;
        internal readonly Component Text;
        internal readonly Component Outline;
        internal Component Icon;
        internal RectTransform IconRect;
        /// Owner's clock time before which a failed icon is not requested again.
        internal float IconRetryAt;
        internal Sprite Sprite;
        internal int Frame;
        internal bool Visible = true;

        private string label;
        private float scale = -1f;
        private float x = float.NaN;
        private float y = float.NaN;
        private bool textColored;
        private Color textColor;
        private bool iconColored;
        private Color iconColor;
        private bool outlined;
        private Color outlineColor;

        internal Marker(GameObject root, RectTransform rect, Component text, Component outline)
        {
            Root = root;
            Rect = rect;
            Text = text;
            Outline = outline;
        }

        internal void Update(LabelLayout layout, float newScale, float newX, float newY, string newLabel)
        {
            if (scale != newScale)
            {
                scale = newScale;
                Rect.sizeDelta = new Vector2(layout.Width * scale, layout.Height * scale);
                Ui.SetFontSize(Text, Ui.Round(layout.FontSize * scale));
                if (IconRect != null)
                {
                    SizeIcon(layout, scale);
                }
            }
            newX = Ui.Round(newX);
            newY = Ui.Round(newY);
            if (x != newX || y != newY)
            {
                x = newX;
                y = newY;
                Rect.anchoredPosition = new Vector2(x, y);
            }
            if (label != newLabel)
            {
                label = newLabel;
                Ui.SetText(Text, label);
            }
        }

        internal void SizeIcon(LabelLayout layout, float iconScale)
        {
            IconRect.sizeDelta = new Vector2(layout.IconSize * iconScale, layout.IconSize * iconScale);
            IconRect.anchoredPosition = new Vector2(layout.IconX * iconScale, 0f);
        }

        internal void RemoveIcon()
        {
            GameObject node = IconRect.gameObject;
            // Destruction is deferred, so hide the icon first.
            node.SetActive(false);
            UnityEngine.Object.Destroy(node);
            Icon = null;
            IconRect = null;
            Sprite = null;
            iconColored = false;
        }

        internal void SetTextColor(Color color)
        {
            if (!textColored || !Ui.Same(textColor, color))
            {
                textColored = true;
                textColor = color;
                Ui.SetColor(Text, color);
            }
        }

        internal void SetOutline(Color color, float distance)
        {
            if (!outlined || !Ui.Same(outlineColor, color))
            {
                outlined = true;
                outlineColor = color;
                Ui.SetOutline(Outline, color, distance);
            }
        }

        internal void SetIcon(Sprite sprite, Color color)
        {
            if (!ReferenceEquals(Sprite, sprite))
            {
                Sprite = sprite;
                Ui.SetSprite(Icon, sprite);
            }
            if (!iconColored || !Ui.Same(iconColor, color))
            {
                iconColored = true;
                iconColor = color;
                Ui.SetColor(Icon, color);
            }
        }
    }

    /// UnityEngine.UI and font access. Neither assembly may be referenced by the hotfix DLL.
    internal static class Ui
    {
        internal const int AlignMiddleLeft = 3;
        internal const int AlignMiddleCenter = 4;

        private static readonly GameMethod createOsFont = new GameMethod("CreateDynamicFontFromOSFont");
        private static readonly GameMethod setFont = new GameMethod("set_font");
        private static readonly GameMethod setFontSize = new GameMethod("set_fontSize");
        private static readonly GameMethod setText = new GameMethod("set_text");
        private static readonly GameMethod setColor = new GameMethod("set_color");
        private static readonly GameMethod setAlignment = new GameMethod("set_alignment");
        private static readonly GameMethod setHorizontalOverflow = new GameMethod("set_horizontalOverflow");
        private static readonly GameMethod setRaycastTarget = new GameMethod("set_raycastTarget");
        private static readonly GameMethod setPreserveAspect = new GameMethod("set_preserveAspect");
        private static readonly GameMethod setSprite = new GameMethod("set_sprite");
        private static readonly GameMethod setEffectColor = new GameMethod("set_effectColor");
        private static readonly GameMethod setEffectDistance = new GameMethod("set_effectDistance");
        private static readonly GameMethod loadSprite = new GameMethod("LoadSprite");
        private static readonly GameValue sprite = new GameValue("sprite");

        internal static Type ImageType
        {
            get { return Game.RequireType("UnityEngine.UI.Image"); }
        }

        /// The game's Image subclass that loads atlas sprites by path, or null.
        internal static Type SpriteLoaderType
        {
            get { return Game.FindType("Lens.Framework.UI.LImage"); }
        }

        internal static int Round(float value)
        {
            return (int)Math.Floor(value + 0.5f);
        }

        internal static bool Same(Color a, Color b)
        {
            return a.r == b.r && a.g == b.g && a.b == b.b && a.a == b.a;
        }

        /// A dynamic OS font covering Japanese and Chinese names. `owned` is false for the shared
        /// built-in font, which must never be destroyed.
        internal static UnityEngine.Object CreateFont(int size, out bool owned)
        {
            Type type = Game.RequireType("UnityEngine.Font");
            string[] names = { "Yu Gothic UI", "Meiryo", "Microsoft YaHei", "Segoe UI" };
            UnityEngine.Object font = null;
            try
            {
                font = createOsFont.CallStatic(type, new object[] { names, size }) as UnityEngine.Object;
            }
            catch (Exception error)
            {
                HudLog.Write("font", Game.Describe(error));
            }
            owned = font != null && font;
            if (!owned)
            {
                font = Resources.GetBuiltinResource(type, "LegacyRuntime.ttf");
            }
            return font;
        }

        internal static Component AddText(GameObject root, UnityEngine.Object font, int alignment)
        {
            Component text = root.AddComponent(Game.RequireType("UnityEngine.UI.Text"));
            setFont.Call(text, font);
            setAlignment.CallEnum(text, alignment);
            setHorizontalOverflow.CallEnum(text, 1);
            setRaycastTarget.Call(text, false);
            return text;
        }

        internal static Component AddOutline(GameObject root)
        {
            return root.AddComponent(Game.RequireType("UnityEngine.UI.Outline"));
        }

        internal static Component AddImage(GameObject root, Type type)
        {
            Component image = root.AddComponent(type);
            setPreserveAspect.Call(image, true);
            setRaycastTarget.Call(image, false);
            return image;
        }

        internal static void Anchor(Transform node, Transform parent, float x, float y)
        {
            RectTransform rect = (RectTransform)node;
            rect.SetParent(parent, false);
            rect.anchorMin = new Vector2(x, y);
            rect.anchorMax = new Vector2(x, y);
        }

        internal static void SetOutline(Component outline, Color color, float distance)
        {
            setEffectColor.Call(outline, color);
            setEffectDistance.Call(outline, new Vector2(distance, -distance));
        }

        internal static void SetFontSize(Component text, int size)
        {
            setFontSize.Call(text, size);
        }

        internal static void SetText(Component text, string value)
        {
            setText.Call(text, value);
        }

        internal static void SetColor(Component graphic, Color color)
        {
            setColor.Call(graphic, color);
        }

        internal static void SetSprite(Component image, Sprite value)
        {
            setSprite.Call(image, value);
        }

        internal static Sprite GetSprite(Component image)
        {
            return sprite.Get(image) as Sprite;
        }

        /// Ask an LImage to load an atlas sprite asynchronously. Returns false if the request fails.
        internal static bool LoadSprite(Component loader, string path)
        {
            try
            {
                Type loadType = Game.RequireType("Azur.Gameplay.UI.ELImageLoadType");
                loadSprite.Call(loader, path, true, Enum.ToObject(loadType, 2), null);
                return true;
            }
            catch (Exception error)
            {
                HudLog.Write("sprite", path + " " + Game.Describe(error));
                return false;
            }
        }

        /// First entry of a config string array if it is under `prefix`, else null.
        internal static string FirstIcon(object files, string prefix)
        {
            Array paths = files as Array;
            string path = paths != null && paths.Length > 0 ? paths.GetValue(0) as string : null;
            return path != null && path.StartsWith(prefix, StringComparison.Ordinal) ? path : null;
        }
    }

    /// Screen-space canvas holding one mod's labels, created on first use.
    internal sealed class Overlay
    {
        internal readonly LabelLayout Layout;
        internal GameObject Root;

        private readonly string name;
        private readonly int sortingOrder;
        private readonly Color outlineColor;
        private readonly float outlineDistance;
        private readonly Dictionary<int, Marker> markers = new Dictionary<int, Marker>();

        // Occupied label positions this frame. Plain arrays because a generic over a struct from this
        // assembly has no precompiled code in the game.
        private float[] placedX = new float[32];
        private float[] placedY = new float[32];
        private int placedCount;

        private UnityEngine.Object font;
        private bool ownsFont;
        private bool rootVisible;
        private int frame;
        private Camera camera;
        private float width;
        private float height;

        internal float Scale { get; private set; }

        internal Overlay(string name, int sortingOrder, LabelLayout layout, Color outline, float distance)
        {
            this.name = name;
            this.sortingOrder = sortingOrder;
            Layout = layout;
            outlineColor = outline;
            outlineDistance = distance;
        }

        /// Returns false when nothing can be drawn because no main camera exists.
        internal bool BeginDraw()
        {
            frame++;
            placedCount = 0;
            camera = Camera.main;
            if (camera == null || !camera)
            {
                return false;
            }
            width = Screen.width;
            height = Screen.height;
            Scale = Math.Max(0.75f, Math.Min(1.75f, height / 1080f));
            return true;
        }

        /// Project a world position to a label position. Targets off screen or behind the camera are
        /// moved to the nearest screen edge and get a direction arrow.
        internal bool Project(Vector3 world, out float x, out float y, out string arrow)
        {
            Vector3 view = camera.WorldToViewportPoint(world);
            x = (view.x - 0.5f) * width;
            y = (view.y - 0.5f) * height;
            arrow = "";
            if (!Game.IsFinite(x) || !Game.IsFinite(y))
            {
                return false;
            }
            bool behind = view.z <= 0f;
            if (behind)
            {
                x = -x;
                y = -y;
            }
            float inset = x >= 0f ? Layout.InsetRight : Layout.InsetLeft;
            float maxX = Math.Max(1f, width / 2f - inset * Scale);
            float maxY = Math.Max(1f, height / 2f - Layout.InsetY * Scale);
            if (!behind && Math.Abs(x) <= maxX && Math.Abs(y) <= maxY)
            {
                y = Math.Max(-maxY, Math.Min(maxY, y + Layout.OffsetY * Scale));
                return true;
            }
            if (Math.Abs(x) + Math.Abs(y) < 0.001f)
            {
                y = -1f;
            }
            float overX = Math.Abs(x) / maxX;
            float overY = Math.Abs(y) / maxY;
            if (overX >= overY)
            {
                arrow = x < 0f ? "\u2190 " : "\u2192 ";
            }
            else
            {
                arrow = y < 0f ? "\u2193 " : "\u2191 ";
            }
            float shrink = Math.Max(overX, overY);
            x /= shrink;
            y /= shrink;
            return true;
        }

        /// Place a label for `key`, stacking it above or below labels already drawn this frame.
        /// The returned marker still needs its colors and icon.
        internal Marker Draw(int key, float x, float y, string label)
        {
            EnsureRoot();
            // Shown before anything is added, so new components run their setup immediately.
            ShowRoot(true);
            y = Stack(x, y);
            Marker marker;
            if (!markers.TryGetValue(key, out marker))
            {
                marker = CreateMarker();
                markers[key] = marker;
            }
            marker.Frame = frame;
            if (!marker.Visible)
            {
                marker.Root.SetActive(true);
                marker.Visible = true;
            }
            marker.Update(Layout, Scale, x, y, label);
            return marker;
        }

        /// Hide every marker that was not drawn since `BeginDraw`.
        internal void EndDraw()
        {
            foreach (KeyValuePair<int, Marker> entry in markers)
            {
                Marker marker = entry.Value;
                if (marker.Visible && marker.Frame != frame)
                {
                    marker.Root.SetActive(false);
                    marker.Visible = false;
                }
            }
            ShowRoot(placedCount > 0);
        }

        internal void Hide()
        {
            ShowRoot(false);
        }

        internal void Destroy()
        {
            if (Root != null)
            {
                UnityEngine.Object.Destroy(Root);
            }
            if (ownsFont)
            {
                UnityEngine.Object.Destroy(font);
            }
            Root = null;
            font = null;
            ownsFont = false;
            rootVisible = false;
            markers.Clear();
        }

        internal void EnsureRoot()
        {
            if (Root != null)
            {
                if (Root)
                {
                    return;
                }
                Destroy();
            }
            GameObject root = new GameObject(name);
            try
            {
                root.SetActive(false);
                Canvas canvas = (Canvas)root.AddComponent(typeof(Canvas));
                canvas.renderMode = RenderMode.ScreenSpaceOverlay;
                canvas.sortingOrder = sortingOrder;
                UnityEngine.Object.DontDestroyOnLoad(root);
                font = Ui.CreateFont(Layout.FontSize, out ownsFont);
                if (ownsFont)
                {
                    font.hideFlags = HideFlags.DontUnloadUnusedAsset;
                }
            }
            catch
            {
                UnityEngine.Object.Destroy(root);
                throw;
            }
            Root = root;
        }

        internal void AttachIcon(Marker marker, Type imageType)
        {
            GameObject node = new GameObject("Icon");
            // Parented first, so destroying the marker also destroys an icon that failed halfway.
            RectTransform rect = (RectTransform)node.AddComponent(typeof(RectTransform));
            Ui.Anchor(rect, marker.Rect, 0f, 0.5f);
            marker.Icon = Ui.AddImage(node, imageType);
            marker.IconRect = rect;
            marker.SizeIcon(Layout, Scale);
        }

        private void ShowRoot(bool visible)
        {
            if (Root != null && rootVisible != visible)
            {
                Root.SetActive(visible);
                rootVisible = visible;
            }
        }

        private Marker CreateMarker()
        {
            GameObject node = new GameObject("Marker");
            try
            {
                Component text = Ui.AddText(node, font, Layout.Alignment);
                Ui.Anchor(node.transform, Root.transform, 0.5f, 0.5f);
                Component outline = Ui.AddOutline(node);
                Ui.SetOutline(outline, outlineColor, outlineDistance);
                return new Marker(node, (RectTransform)node.transform, text, outline);
            }
            catch
            {
                UnityEngine.Object.Destroy(node);
                throw;
            }
        }

        private float Stack(float x, float y)
        {
            float limit = Math.Max(1f, height / 2f - Layout.StackInsetY * Scale);
            float gap = Layout.StackGap * Scale;
            float chosen = y;
            // Try the original row, then alternate one row up, one down, two up, and so on.
            for (int i = 0; i <= Layout.StackSteps * 2; i++)
            {
                int row = i % 2 == 1 ? (i + 1) / 2 : -i / 2;
                float candidate = Math.Max(-limit, Math.Min(limit, y + row * gap));
                if (IsFree(x, candidate, gap))
                {
                    chosen = candidate;
                    break;
                }
            }
            if (placedCount == placedX.Length)
            {
                placedX = Grow(placedX);
                placedY = Grow(placedY);
            }
            placedX[placedCount] = x;
            placedY[placedCount] = chosen;
            placedCount++;
            return chosen;
        }

        private static float[] Grow(float[] values)
        {
            float[] larger = new float[values.Length * 2];
            Array.Copy(values, larger, values.Length);
            return larger;
        }

        private bool IsFree(float x, float y, float gap)
        {
            for (int i = 0; i < placedCount; i++)
            {
                if (Math.Abs(placedX[i] - x) < Layout.StackWidth * Scale
                    && Math.Abs(placedY[i] - y) < gap - 0.1f)
                {
                    return false;
                }
            }
            return true;
        }
    }
}
