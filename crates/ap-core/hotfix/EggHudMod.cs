using System;
using System.Collections.Generic;
using UnityEngine;

namespace ApPatcher.KiboHud
{
    /// Marks every Kibo egg on the current open-world map, colored by rarity.
    internal sealed class EggHudMod : HudMod
    {
        private const float MapScanInterval = 0.9f;
        private const float UnitScanInterval = 2.7f;
        private const float DrawInterval = 1f / 60f;
        private const string DefaultIcon = "UI/Icon/MapNode/tex_icon_mapnode_kiboegg.png";

        private static readonly GameMethod getServerData = new GameMethod("GetServerData");
        private static readonly GameMethod getDynamicData = new GameMethod("GetDynamicData");
        private static readonly GameValue dataActive = new GameValue("active");
        private static readonly GameValue dataComplete = new GameValue("complete");
        private static readonly GameValue hasBornPosition = new GameValue("hasBornPositionSet");
        private static readonly GameValue bornPosition = new GameValue("bornPosition");
        private static readonly GameValue dynamicId = new GameValue("worldMapId");
        private static readonly GameValue dynamicSpawner = new GameValue("spawnerId");
        private static readonly GameValue dynamicPosition = new GameValue("pos");
        private static readonly GameValue configSpawner = new GameValue("spawnerId");
        private static readonly GameValue configPosition = new GameValue("Position");
        private static readonly GameValue unitKind = new GameValue("ObjectType");
        private static readonly GameValue unitMapId = new GameValue("WorldMapId");
        private static readonly GameValue unitActive = new GameValue("LogicActive");
        private static readonly GameValue unitPosition = new GameValue("logicPosition");
        private static readonly GameValue unitSpawner = new GameValue("SpawnerId");
        private static readonly GameTable worldTable = new GameTable("TDWorldmapTable");

        private static readonly Color[] rarityColors =
        {
            new Color(0.67f, 0.71f, 0.76f, 1f),
            new Color(0.94f, 0.95f, 0.96f, 1f),
            new Color(0.48f, 0.93f, 0.58f, 1f),
            new Color(0.42f, 0.77f, 1f, 1f),
            new Color(0.78f, 0.58f, 1f, 1f),
            new Color(1f, 0.77f, 0.30f, 1f),
            new Color(1f, 0.47f, 0.42f, 1f)
        };
        private static readonly Color white = new Color(1f, 1f, 1f, 1f);
        private static readonly Color normalOutline = new Color(0.08f, 0.05f, 0.02f, 0.95f);
        private static readonly Color specialOutline = new Color(0.61f, 0.34f, 0.96f, 0.98f);

        private sealed class Target
        {
            internal int Id;
            internal Vector3 Position;
            internal int Rarity;
            internal string Icon;
            internal bool Special;
        }

        private readonly int meters;
        private readonly Overlay overlay;
        private readonly EggSprites sprites;
        private readonly EggCatalog catalog = new EggCatalog();

        private object eggKind;
        private List<Target> targets = new List<Target>();
        private List<int> unitIds = new List<int>();
        private int scene;
        private float drawClock;
        private float mapClock = MapScanInterval;
        private float unitClock = UnitScanInterval;

        internal EggHudMod(int meters)
        {
            this.meters = meters;
            LabelLayout layout = new LabelLayout();
            layout.InsetLeft = 180f;
            layout.InsetRight = 180f;
            layout.InsetY = 48f;
            layout.OffsetY = 22f;
            layout.StackInsetY = 48f;
            layout.StackGap = 21f;
            layout.StackWidth = 86f;
            layout.StackSteps = 4;
            layout.Width = 70f;
            layout.Height = 25f;
            layout.FontSize = 15;
            layout.Alignment = Ui.AlignMiddleLeft;
            layout.IconSize = 20f;
            layout.IconX = -12f;
            overlay = new Overlay("ApPatcher_KiboEggHud", 29800, layout, normalOutline, 1f);
            sprites = new EggSprites(overlay);
        }

        internal override string Name
        {
            get { return "egg_hud"; }
        }

        internal override void Reset()
        {
            sprites.Clear();
            overlay.Destroy();
            targets = new List<Target>();
            unitIds = new List<int>();
            scene = 0;
            mapClock = MapScanInterval;
            unitClock = UnitScanInterval;
        }

        internal override void Tick(WorldView world, float dt)
        {
            drawClock += dt;
            mapClock += dt;
            unitClock += dt;
            if (drawClock < DrawInterval)
            {
                return;
            }
            drawClock = 0f;

            WorldState state = world.State;
            if (state == WorldState.OtherPage)
            {
                overlay.Hide();
                return;
            }
            if (state != WorldState.Ready || scene != world.SceneId)
            {
                // Atlas sprites are released with the scene, so the overlay is rebuilt.
                if (scene != 0)
                {
                    Reset();
                }
                if (state != WorldState.Ready)
                {
                    return;
                }
                scene = world.SceneId;
            }

            if (catalog.Advance())
            {
                // Portraits just became available; pick them up without waiting for the next scan.
                mapClock = MapScanInterval;
            }
            if (mapClock >= MapScanInterval)
            {
                mapClock = 0f;
                Scan(world);
            }
            Draw(world);
        }

        private void Scan(WorldView world)
        {
            if (eggKind == null)
            {
                eggKind = WorldView.WorldObjectType("KiboEgg");
            }
            Dictionary<int, Target> found = new Dictionary<int, Target>();
            AddMapEggs(world, found, false);
            AddMapEggs(world, found, true);
            int mapped = found.Count;

            object units = world.Units;
            if (units != null)
            {
                if (unitClock >= UnitScanInterval)
                {
                    unitClock = 0f;
                    unitIds = FindEggUnits(units);
                }
                // A loaded egg knows its real position, which may differ from the map record.
                List<int> ids = new List<int>(found.Keys);
                ids.AddRange(unitIds);
                for (int i = 0; i < ids.Count; i++)
                {
                    AddUnitEgg(units, ids[i], found);
                }
            }

            List<Target> sorted = new List<Target>(found.Values);
            // A stable order keeps stacked labels from swapping places between scans.
            sorted.Sort(CompareId);
            targets = sorted;
            HudLog.Write("egg_hud.scan",
                "eggs=" + sorted.Count.ToString() + " from_map=" + mapped.ToString());
        }

        private static int CompareId(Target a, Target b)
        {
            return a.Id.CompareTo(b.Id);
        }

        private void AddMapEggs(WorldView world, Dictionary<int, Target> found, bool dynamicOnly)
        {
            object ids = world.MapObjects(eggKind, dynamicOnly);
            int count = ids == null ? 0 : Collection.Count(ids);
            for (int i = 0; i < count; i++)
            {
                int id = Game.ToInt(Collection.At(ids, i));
                object data = found.ContainsKey(id) ? null : getServerData.Call(world.Map, id);
                if (data == null || !Game.IsTrue(dataActive.Get(data)) || Game.IsTrue(dataComplete.Get(data)))
                {
                    continue;
                }
                object position = null;
                int spawner = 0;
                object spawned = getDynamicData.Call(world.Map, id);
                if (spawned != null && Game.ToInt(dynamicId.Get(spawned)) == id)
                {
                    spawner = Game.ToInt(dynamicSpawner.Get(spawned));
                    position = dynamicPosition.Get(spawned);
                }
                else if (!dynamicOnly)
                {
                    object config = worldTable.RowById(id, scene);
                    if (config != null)
                    {
                        spawner = Game.ToInt(configSpawner.Get(config));
                        position = configPosition.Get(config);
                    }
                }
                if (Game.IsTrue(hasBornPosition.Get(data)))
                {
                    position = bornPosition.Get(data);
                }
                if (position != null)
                {
                    AddTarget(found, id, (Vector3)position, spawner);
                }
            }
        }

        private List<int> FindEggUnits(object units)
        {
            List<int> ids = new List<int>();
            Cursor cursor = Collection.Values(units);
            while (cursor.MoveNext())
            {
                object unit = cursor.Current;
                object kind;
                if (unit != null && unitKind.TryGet(unit, out kind) && eggKind.Equals(kind))
                {
                    ids.Add(Game.ToInt(unitMapId.Get(unit)));
                }
            }
            return ids;
        }

        private void AddUnitEgg(object units, int id, Dictionary<int, Target> found)
        {
            object unit = Collection.Find(units, id);
            object kind;
            if (unit != null && unitKind.TryGet(unit, out kind) && eggKind.Equals(kind) && Game.IsTrue(unitActive.Get(unit)))
            {
                AddTarget(found, id, (Vector3)unitPosition.Get(unit), Game.ToInt(unitSpawner.Get(unit)));
            }
        }

        /// Add an egg, or refine one already found under the same id.
        private void AddTarget(Dictionary<int, Target> found, int id, Vector3 position, int spawner)
        {
            if (!Distance.IsUsable(position))
            {
                return;
            }
            Target target;
            if (!found.TryGetValue(id, out target))
            {
                target = new Target();
                target.Id = id;
                target.Icon = DefaultIcon;
                found[id] = target;
            }
            target.Position = position;
            EggKind kind = catalog.Find(spawner);
            if (kind.Known)
            {
                target.Rarity = kind.Rarity;
            }
            target.Icon = kind.Portrait ?? kind.Icon ?? target.Icon;
            target.Special |= kind.Special;
        }

        private void Draw(WorldView world)
        {
            if (targets.Count == 0 || !overlay.BeginDraw())
            {
                overlay.Hide();
                return;
            }
            sprites.Poll();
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
                Marker marker = overlay.Draw(target.Id, x, y, arrow + Distance.Label(distance) + "m");
                if (marker.Icon == null)
                {
                    overlay.AttachIcon(marker, Ui.ImageType);
                }
                Color color = rarityColors[target.Rarity];
                Sprite sprite = sprites.Find(target.Icon);
                marker.SetTextColor(color);
                marker.SetIcon(sprite ?? sprites.Fallback(), sprite != null ? white : color);
                marker.SetOutline(target.Special ? specialOutline : normalOutline, target.Special ? 1.15f : 1f);
            }
            overlay.EndDraw();
        }
    }

    /// What is known about the eggs one spawner produces.
    internal sealed class EggKind
    {
        /// Listed in the egg table, so `Rarity` is meaningful.
        internal bool Known;
        internal int Rarity;
        internal int Element;
        internal string Icon;
        internal bool Special;
        internal string Portrait;
        /// Species names to look up once the portrait index is complete.
        internal string[] Species;
    }

    /// Egg rarity and artwork by spawner id, and species portraits by localized name.
    internal sealed class EggCatalog
    {
        private const int PetRowsPerTick = 32;
        private const int MaxRarity = 6;

        private static readonly GameTable eggTable = new GameTable("TDPetEggTable");
        private static readonly GameTable petTable = new GameTable("TDPetTable");
        private static readonly GameTable spawnerTable = new GameTable("TDWorldSpawnerTable");
        private static readonly GameValue eggSpawner = new GameValue("worldItemId");
        private static readonly GameValue eggRarity = new GameValue("rarity");
        private static readonly GameValue eggElement = new GameValue("element");
        private static readonly GameValue eggImage = new GameValue("eggImg");
        private static readonly GameValue rowName = new GameValue("name");
        private static readonly GameValue petIcon = new GameValue("petIcon");

        private Dictionary<int, EggKind> kinds;
        private readonly Dictionary<int, EggKind> named = new Dictionary<int, EggKind>();
        /// Portrait path by species name; empty when several species share a name.
        private readonly Dictionary<string, string> portraits = new Dictionary<string, string>();
        private Cursor petRows;
        private bool portraitsReady;

        /// Continue building the index. Returns true on the call that completes the portraits.
        internal bool Advance()
        {
            if (portraitsReady)
            {
                return false;
            }
            if (kinds == null)
            {
                kinds = ReadEggs();
            }
            if (petRows == null)
            {
                petRows = petTable.Keys();
            }
            for (int i = 0; i < PetRowsPerTick; i++)
            {
                if (!petRows.MoveNext())
                {
                    petRows = null;
                    portraitsReady = true;
                    return true;
                }
                AddPortrait(petTable.Row(Game.ToInt(petRows.Current)));
            }
            return false;
        }

        internal EggKind Find(int spawner)
        {
            EggKind kind;
            if (!named.TryGetValue(spawner, out kind))
            {
                if (!kinds.TryGetValue(spawner, out kind))
                {
                    kind = new EggKind();
                }
                if (spawner > 0)
                {
                    object row = spawnerTable.RowById(spawner);
                    EggName name = EggName.Parse(row == null ? "" : TextOf(row));
                    kind.Special = name.Special;
                    kind.Species = name.Species;
                }
                named[spawner] = kind;
            }
            if (portraitsReady && kind.Species != null)
            {
                for (int i = 0; i < kind.Species.Length && kind.Portrait == null; i++)
                {
                    string path;
                    if (portraits.TryGetValue(kind.Species[i], out path) && path.Length > 0)
                    {
                        kind.Portrait = path;
                    }
                }
                kind.Species = null;
            }
            return kind;
        }

        private static string TextOf(object row)
        {
            object name = rowName.Get(row);
            return (name == null ? null : name.ToString()) ?? "";
        }

        private void AddPortrait(object row)
        {
            string name = TextOf(row).Trim();
            string icon = Ui.FirstIcon(petIcon.Get(row), "UI/Icon/Pet/");
            if (name.Length == 0 || icon == null)
            {
                return;
            }
            string previous;
            portraits[name] = !portraits.TryGetValue(name, out previous) || previous == icon ? icon : "";
        }

        /// Several egg rows can share a spawner. Whatever they disagree on is treated as unknown.
        private static Dictionary<int, EggKind> ReadEggs()
        {
            Dictionary<int, EggKind> result = new Dictionary<int, EggKind>();
            Dictionary<int, EggKind> plainest = new Dictionary<int, EggKind>();
            Cursor keys = eggTable.Keys();
            while (keys.MoveNext())
            {
                object row = eggTable.Row(Game.ToInt(keys.Current));
                int spawner = Game.ToInt(eggSpawner.Get(row));
                if (spawner <= 0)
                {
                    continue;
                }
                EggKind read = new EggKind();
                read.Known = true;
                read.Rarity = Game.ToInt(eggRarity.Get(row));
                if (read.Rarity < 0 || read.Rarity > MaxRarity)
                {
                    read.Rarity = 0;
                }
                read.Element = Game.ToInt(eggElement.Get(row));
                read.Icon = Ui.FirstIcon(eggImage.Get(row), "UI/Icon/PetEgg/");

                EggKind best;
                if (read.Element > 0 && read.Icon != null
                    && (!plainest.TryGetValue(read.Element, out best) || IsPlainer(read, best)))
                {
                    EggKind copy = new EggKind();
                    copy.Rarity = read.Rarity;
                    copy.Icon = read.Icon;
                    plainest[read.Element] = copy;
                }

                EggKind merged;
                if (!result.TryGetValue(spawner, out merged))
                {
                    result[spawner] = read;
                    continue;
                }
                merged.Rarity = merged.Rarity == read.Rarity ? merged.Rarity : 0;
                merged.Element = merged.Element == read.Element ? merged.Element : 0;
                merged.Icon = merged.Icon == read.Icon ? merged.Icon : null;
            }
            foreach (KeyValuePair<int, EggKind> entry in result)
            {
                EggKind kind = entry.Value;
                EggKind substitute;
                if (kind.Element <= 0)
                {
                    kind.Icon = null;
                }
                else if (kind.Icon == null && plainest.TryGetValue(kind.Element, out substitute))
                {
                    kind.Icon = substitute.Icon;
                }
            }
            return result;
        }

        private static bool IsPlainer(EggKind a, EggKind b)
        {
            return a.Rarity != b.Rarity
                ? a.Rarity < b.Rarity
                : string.CompareOrdinal(a.Icon, b.Icon) < 0;
        }
    }

    /// The parts of a localized egg name: "Rare Kibo Egg - Rockoro", "希少なキボのタマゴ・火".
    internal sealed class EggName
    {
        private const string Separators = "-\uff0d\u2010\u2013\u2014\u30fb\u00b7:\uff1a";

        private static readonly string[] kiboEgg = { "奇波蛋", "キボのタマゴ", "キボの卵", "Kibo Egg" };
        private static readonly string[] anyEgg = { "タマゴ", "卵", "Egg" };
        private static readonly string[] eggSuffixes = { "のタマゴ", "の卵", "的蛋", "蛋", " Egg" };
        private static readonly string[] elementSuffixes = { "属性", "屬性", " Element" };

        private static readonly string[] elements =
        {
            "水", "火", "暗", "闇", "冰", "氷", "风", "風", "木", "草", "地", "土", "雷", "光", "無", "无",
            "Water", "Fire", "Dark", "Ice", "Wind", "Wood", "Grass", "Earth", "Ground", "Lightning",
            "Thunder", "Electric", "Light", "Neutral"
        };

        private static readonly string[] specialStarts =
        {
            // Chinese
            "奇特", "稀有", "珍稀", "罕见", "罕見", "特殊", "健康", "神秘", "星彩", "闪耀", "閃耀",
            "闪光", "閃光", "恒光", "恆光", "异色", "異色",
            // Japanese
            "独特", "希少", "レア", "珍しい", "謎", "不思議", "輝く", "煌めく", "きらめく", "色違い"
        };

        private static readonly string[] specialWords =
        {
            "Rare", "Shiny", "Star", "Stellar", "Special", "Mysterious", "Exotic", "Unique", "Healthy",
            "Color", "Colors", "Radiant", "Constant-Light", "Everlight"
        };

        internal bool Special;
        /// Possible species names, most literal first.
        internal string[] Species = new string[0];

        internal static EggName Parse(string text)
        {
            EggName result = new EggName();
            int at;
            int length;
            if (!FindFirst(text, kiboEgg, out at, out length) && !FindFirst(text, anyEgg, out at, out length))
            {
                return result;
            }
            string prefix = text.Substring(0, at).Trim();
            string suffix = text.Substring(at + length).Trim();
            result.Special = IsSpecial(prefix);

            string species;
            if (suffix.Length > 0 && Separators.IndexOf(suffix[0]) >= 0)
            {
                species = suffix.TrimStart((Separators + " ").ToCharArray());
                int note = species.IndexOfAny(new char[] { '(', '\uff08' });
                species = (note < 0 ? species : species.Substring(0, note)).Trim();
            }
            else
            {
                // No species after the egg, so it may come before: "A Rockoro egg", "ロッコロのタマゴ".
                species = WithoutPossessive(prefix);
            }
            string bare = WithoutSuffix(species, eggSuffixes);
            if (bare.Length > 0 && !Contains(elements, WithoutSuffix(bare, elementSuffixes)))
            {
                result.Species = bare == species ? new string[] { species } : new string[] { species, bare };
            }
            return result;
        }

        private static bool FindFirst(string text, string[] markers, out int at, out int length)
        {
            for (int i = 0; i < markers.Length; i++)
            {
                at = FindWord(text, markers[i]);
                if (at >= 0)
                {
                    length = markers[i].Length;
                    return true;
                }
            }
            at = -1;
            length = 0;
            return false;
        }

        /// Find `word` ignoring case. A Latin word must not be part of a longer one.
        private static int FindWord(string text, string word)
        {
            int at = text.IndexOf(word, StringComparison.OrdinalIgnoreCase);
            while (at >= 0)
            {
                int end = at + word.Length;
                if (!IsLatin(word[0])
                    || ((at == 0 || !IsLatin(text[at - 1])) && (end == text.Length || !IsLatin(text[end]))))
                {
                    return at;
                }
                at = text.IndexOf(word, at + 1, StringComparison.OrdinalIgnoreCase);
            }
            return -1;
        }

        private static bool IsLatin(char c)
        {
            return (c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z');
        }

        private static bool IsSpecial(string prefix)
        {
            for (int i = 0; i < specialStarts.Length; i++)
            {
                if (prefix.StartsWith(specialStarts[i], StringComparison.Ordinal))
                {
                    return true;
                }
            }
            for (int i = 0; i < specialWords.Length; i++)
            {
                if (FindWord(prefix, specialWords[i]) >= 0)
                {
                    return true;
                }
            }
            return false;
        }

        private static string WithoutPossessive(string prefix)
        {
            string[] articles = { "A ", "An " };
            for (int i = 0; i < articles.Length; i++)
            {
                if (prefix.StartsWith(articles[i], StringComparison.OrdinalIgnoreCase))
                {
                    prefix = prefix.Substring(articles[i].Length);
                    break;
                }
            }
            return WithoutSuffix(prefix, new string[] { "の", "'s", "\u2019s" });
        }

        private static string WithoutSuffix(string text, string[] suffixes)
        {
            for (int i = 0; i < suffixes.Length; i++)
            {
                if (text.EndsWith(suffixes[i], StringComparison.OrdinalIgnoreCase))
                {
                    return text.Substring(0, text.Length - suffixes[i].Length).Trim();
                }
            }
            return text;
        }

        private static bool Contains(string[] values, string value)
        {
            for (int i = 0; i < values.Length; i++)
            {
                if (string.Equals(values[i], value, StringComparison.OrdinalIgnoreCase))
                {
                    return true;
                }
            }
            return false;
        }
    }

    /// Atlas sprites for the egg overlay. Each is loaded by a hidden loader object that also keeps
    /// it alive, so the sprites must be dropped together with the overlay.
    internal sealed class EggSprites
    {
        private const int DrawsPerPoll = 6;
        private const int MaxPolls = 40;
        private const int FallbackWidth = 24;
        private const int FallbackHeight = 28;

        private sealed class Entry
        {
            internal GameObject Node;
            internal Component Loader;
            internal Sprite Sprite;
            internal int Polls;
        }

        private readonly Overlay overlay;
        private readonly Dictionary<string, Entry> entries = new Dictionary<string, Entry>();
        private Texture2D fallbackTexture;
        private Sprite fallback;
        private int draws;

        internal EggSprites(Overlay overlay)
        {
            this.overlay = overlay;
        }

        /// Forget every sprite. The caller destroys the overlay, which owns the loader objects.
        internal void Clear()
        {
            entries.Clear();
        }

        /// The sprite at `path`, or null while it loads or if it cannot be loaded.
        internal Sprite Find(string path)
        {
            Entry entry;
            if (!entries.TryGetValue(path, out entry))
            {
                entry = Request(path);
                entries[path] = entry;
            }
            return entry.Sprite;
        }

        /// Collect finished loads and request sprites again whose atlas the game has unloaded.
        internal void Poll()
        {
            draws++;
            if (draws < DrawsPerPoll)
            {
                return;
            }
            draws = 0;
            List<string> unloaded = null;
            foreach (KeyValuePair<string, Entry> pair in entries)
            {
                Entry entry = pair.Value;
                if (entry.Sprite != null)
                {
                    if (!IsAlive(entry.Sprite))
                    {
                        unloaded = unloaded ?? new List<string>();
                        unloaded.Add(pair.Key);
                    }
                }
                else if (entry.Loader != null && entry.Polls < MaxPolls)
                {
                    entry.Polls++;
                    Sprite loaded = Ui.GetSprite(entry.Loader);
                    entry.Sprite = IsAlive(loaded) ? loaded : null;
                    if (entry.Sprite == null && entry.Polls == MaxPolls)
                    {
                        HudLog.Write("egg_hud.sprite", "not loaded: " + pair.Key);
                    }
                }
            }
            for (int i = 0; unloaded != null && i < unloaded.Count; i++)
            {
                UnityEngine.Object.Destroy(entries[unloaded[i]].Node);
                entries.Remove(unloaded[i]);
            }
        }

        internal Sprite Fallback()
        {
            if (!IsAlive(fallback))
            {
                CreateFallback();
            }
            return fallback;
        }

        private static bool IsAlive(Sprite sprite)
        {
            return sprite != null && sprite && sprite.texture;
        }

        private Entry Request(string path)
        {
            Entry entry = new Entry();
            Type loaderType = Ui.SpriteLoaderType;
            if (loaderType == null)
            {
                return entry;
            }
            GameObject node = new GameObject("SpriteSource");
            Ui.Anchor(node.AddComponent(typeof(RectTransform)).transform, overlay.Root.transform, 0.5f, 0.5f);
            Component loader = Ui.AddImage(node, loaderType);
            Ui.SetColor(loader, new Color(1f, 1f, 1f, 0f));
            entry.Node = node;
            if (Ui.LoadSprite(loader, path))
            {
                entry.Loader = loader;
            }
            return entry;
        }

        private void CreateFallback()
        {
            if (fallback != null && fallback)
            {
                UnityEngine.Object.Destroy(fallback);
            }
            if (fallbackTexture != null && fallbackTexture)
            {
                UnityEngine.Object.Destroy(fallbackTexture);
            }
            fallbackTexture = new Texture2D(FallbackWidth, FallbackHeight, TextureFormat.RGBA32, false);
            fallbackTexture.hideFlags = HideFlags.DontUnloadUnusedAsset;
            fallbackTexture.LoadRawTextureData(EggPixels());
            fallbackTexture.Apply(false, true);
            fallback = Sprite.Create(
                fallbackTexture, new Rect(0f, 0f, FallbackWidth, FallbackHeight), new Vector2(0.5f, 0.5f));
            fallback.hideFlags = HideFlags.DontUnloadUnusedAsset;
        }

        /// A light egg with a dark rim and a highlight, bottom row first. The icon tint colors it.
        private static byte[] EggPixels()
        {
            byte[] pixels = new byte[FallbackWidth * FallbackHeight * 4];
            for (int row = 0; row < FallbackHeight; row++)
            {
                for (int column = 0; column < FallbackWidth; column++)
                {
                    // -1..1 across the egg, which narrows toward the top.
                    double v = (row + 0.5 - FallbackHeight / 2.0) / (FallbackHeight / 2.0 - 1.0);
                    double u = (column + 0.5 - FallbackWidth / 2.0) / ((FallbackWidth / 2.0 - 1.0) * (0.9 - 0.18 * v));
                    double radius = Math.Sqrt(u * u + v * v);
                    double alpha = Math.Max(0.0, Math.Min(1.0, (1.0 - radius) * 10.0 + 0.5));
                    double rim = Math.Max(0.0, Math.Min(1.0, (0.9 - radius) * 10.0));
                    double shine = Math.Max(0.0, 1.0 - Math.Sqrt((u + 0.35) * (u + 0.35) + (v - 0.35) * (v - 0.35)) * 2.0);
                    double shade = 0.25 + rim * (0.55 + 0.2 * shine);
                    int at = (row * FallbackWidth + column) * 4;
                    byte value = (byte)(Math.Min(1.0, shade) * 255.0);
                    pixels[at] = value;
                    pixels[at + 1] = value;
                    pixels[at + 2] = value;
                    pixels[at + 3] = (byte)(alpha * 255.0);
                }
            }
            return pixels;
        }
    }
}
