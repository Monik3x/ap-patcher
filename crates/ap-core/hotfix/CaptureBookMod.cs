using System;
using System.Collections.Generic;
using UnityEngine;

namespace ApPatcher.KiboHud
{
    /// Marks the nearest catchable Kibo of every species whose capture record is below 5/5.
    internal sealed class CaptureBookMod : HudMod
    {
        private const float ScanInterval = 1.2f;
        private const float DrawInterval = 1f / 30f;
        private const float IconRetrySeconds = 2f;
        private const int GroupsPerTick = 24;
        private const int CaptureGoal = 5;
        private const string EnemyGroupUnit = "Azur.Gameplay.Units.World.WorldEnemyGroup";
        private const string FixedGroupSync = "Azur.Gameplay.World.Service.Map.EnemyGroupSync";
        private const string RandomGroupSync = "Azur.Gameplay.World.Service.Map.RandomEnemyGroupSync";
        private const string EnemyState = "Lens.Gameplay.Modules.Azur.EEnemyUnitStateType";

        private static readonly GameTable enemyTable = new GameTable("TDEnemyTable");
        private static readonly GameTable petTable = new GameTable("TDPetTable");
        private static readonly GameTable worldTable = new GameTable("TDWorldmapTable");
        private static readonly GameTable groupTable = new GameTable("TDWorldEnemyGroupTable");
        private static readonly GameMethod canCatchPet = new GameMethod("CanCatchPet");
        private static readonly GameMethod getBasePetId = new GameMethod("GetBasePetId");
        private static readonly GameValue petName = new GameValue("name");
        private static readonly GameValue petIcon = new GameValue("petIcon");
        private static readonly GameMethod getCatalogInfo = new GameMethod("GetPetCatalogInfo");
        private static readonly GameValue item1 = new GameValue("Item1");
        private static readonly GameValue item2 = new GameValue("Item2");
        private static readonly GameValue logicActive = new GameValue("LogicActive");
        private static readonly GameValue unitGroup = new GameValue("Group");
        private static readonly GameValue groupCenter = new GameValue("GroupCenter");
        private static readonly GameMethod getEnemyUnits = new GameMethod("GetEnemyUnitList");
        private static readonly GameValue stateType = new GameValue("StateType");
        private static readonly GameMethod isAlive = new GameMethod("IsAlive");
        private static readonly GameMethod getPosition = new GameMethod("GetPosition");
        private static readonly GameMethod getConfigId = new GameMethod("GetConfigId");
        private static readonly GameMethod getServerData = new GameMethod("GetServerData");
        private static readonly GameValue dataActive = new GameValue("active");
        private static readonly GameValue dataComplete = new GameValue("complete");
        private static readonly GameValue dataSync = new GameValue("_syncData");
        private static readonly GameValue hasBornPosition = new GameValue("hasBornPositionSet");
        private static readonly GameValue bornPosition = new GameValue("bornPosition");
        private static readonly GameValue configPosition = new GameValue("Position");
        private static readonly GameValue configExpandId = new GameValue("expandId");
        private static readonly GameValue randomResults = new GameValue("RandomResults");
        private static readonly GameValue groupEnemies = new GameValue("enemyList");
        private static readonly GameValue visibleEnemies = new GameValue("VisibleEnemies");

        private sealed class Species
        {
            internal int Id;
            internal string Name;
            internal string Icon;
        }

        private sealed class Target
        {
            internal Species Species;
            internal int Have;
            internal Vector3 Position;
            /// Placed at its group's position because the individual is not loaded yet.
            internal bool Approximate;
        }

        private sealed class Nearest
        {
            internal Target Target;
            internal double Distance;
        }

        private sealed class GroupList
        {
            /// Copied, because the game may change its own list while the pass is running.
            internal int[] Ids;
            internal bool Fixed;
            internal bool Random;
        }

        /// One pass over every enemy group, spread across several ticks.
        private sealed class ScanPass
        {
            internal object PetStore;
            internal object Units;
            internal readonly List<GroupList> Lists = new List<GroupList>();
            internal readonly Dictionary<int, object> Seen = new Dictionary<int, object>();
            /// Captures so far by species id; null for a species that is complete or not counted to 5.
            internal readonly Dictionary<int, object> Progress = new Dictionary<int, object>();
            internal readonly List<Target> Found = new List<Target>();
            internal int List;
            internal int Index;
        }

        private readonly int meters;
        private readonly Overlay overlay;
        private readonly Color textColor = new Color(0.86f, 1f, 0.94f, 1f);

        /// Species by enemy config id; null for an enemy that cannot be caught.
        private readonly Dictionary<int, Species> speciesByEnemy = new Dictionary<int, Species>();
        private readonly Dictionary<int, Species> speciesById = new Dictionary<int, Species>();

        private object[] groupKinds;
        private object stateFinding;
        private object stateLoading;
        private object stateLoaded;

        private List<Target> targets = new List<Target>();
        private ScanPass scan;
        private int scene;
        private float clock;
        private float drawClock;
        private float scanClock = ScanInterval;

        internal CaptureBookMod(int meters)
        {
            this.meters = meters;
            LabelLayout layout = new LabelLayout();
            // Text runs right from the anchor, so the right edge needs more room.
            layout.InsetLeft = 160f;
            layout.InsetRight = 330f;
            layout.InsetY = 65f;
            layout.OffsetY = -24f;
            layout.StackInsetY = 58f;
            layout.StackGap = 24f;
            layout.StackWidth = 180f;
            layout.StackSteps = 5;
            layout.Width = 140f;
            layout.Height = 24f;
            layout.FontSize = 15;
            layout.Alignment = Ui.AlignMiddleLeft;
            layout.IconSize = 21f;
            layout.IconX = -13f;
            overlay = new Overlay(
                "ApPatcher_KiboCaptureHud", 29810, layout, new Color(0.04f, 0.08f, 0.07f, 0.98f), 1f);
        }

        internal override string Name
        {
            get { return "capture_book"; }
        }

        internal override void Reset()
        {
            overlay.Destroy();
            targets = new List<Target>();
            scan = null;
            scene = 0;
            scanClock = ScanInterval;
        }

        internal override void Tick(WorldView world, float dt)
        {
            drawClock += dt;
            if (drawClock < DrawInterval)
            {
                return;
            }
            clock += drawClock;
            scanClock += drawClock;
            drawClock = 0f;

            WorldState state = world.State;
            if (state == WorldState.OtherPage)
            {
                overlay.Hide();
                targets = new List<Target>();
                scan = null;
                scanClock = ScanInterval;
                return;
            }
            if (state != WorldState.Ready || scene != world.SceneId)
            {
                // Portrait sprites do not survive a scene change, so the overlay is rebuilt.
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

            if (scan == null && scanClock >= ScanInterval)
            {
                scanClock = 0f;
                scan = BeginScan(world);
            }
            if (scan != null && Advance(world))
            {
                targets = scan.Found;
                scan = null;
            }
            Draw(world);
        }

        private ScanPass BeginScan(WorldView world)
        {
            if (groupKinds == null)
            {
                stateFinding = Game.EnumValue(EnemyState, "FindPoint");
                stateLoading = Game.EnumValue(EnemyState, "Loading");
                stateLoaded = Game.EnumValue(EnemyState, "Loaded");
                groupKinds = new object[]
                {
                    WorldView.WorldObjectType("FixedEnemies"),
                    WorldView.WorldObjectType("RandomEnemies"),
                    WorldView.WorldObjectType("AffixBoss"),
                    WorldView.WorldObjectType("ChestEnemies")
                };
            }
            ScanPass pass = new ScanPass();
            pass.PetStore = world.Store("Lens.Gameplay.UI.PetStore");
            pass.Units = world.Units;
            if (pass.PetStore == null || pass.Units == null)
            {
                return null;
            }
            for (int kind = 0; kind < groupKinds.Length; kind++)
            {
                for (int source = 0; source < 2; source++)
                {
                    int[] ids = Collection.Ids(world.MapObjects(groupKinds[kind], source == 1));
                    if (ids.Length > 0)
                    {
                        GroupList list = new GroupList();
                        list.Ids = ids;
                        list.Fixed = kind == 0;
                        list.Random = kind == 1;
                        pass.Lists.Add(list);
                    }
                }
            }
            return pass;
        }

        /// Returns true when the pass has covered every group.
        private bool Advance(WorldView world)
        {
            for (int step = 0; step < GroupsPerTick; step++)
            {
                if (scan.List >= scan.Lists.Count)
                {
                    return true;
                }
                GroupList list = scan.Lists[scan.List];
                if (scan.Index >= list.Ids.Length)
                {
                    scan.List++;
                    scan.Index = 0;
                    continue;
                }
                int id = list.Ids[scan.Index];
                scan.Index++;
                if (scan.Seen.ContainsKey(id))
                {
                    continue;
                }
                scan.Seen[id] = null;
                object unit = Collection.Find(scan.Units, id);
                if (unit == null || !ReadLoadedGroup(unit))
                {
                    ReadMapGroup(world, list, id);
                }
            }
            return false;
        }

        /// Read the individuals of a group the client has spawned. Returns false when the unit is not
        /// an active enemy group, so the map record should be used instead.
        private bool ReadLoadedGroup(object unit)
        {
            if (unit.GetType().FullName != EnemyGroupUnit || !Game.IsTrue(logicActive.Get(unit)))
            {
                return false;
            }
            object group = unitGroup.Get(unit);
            object members = group == null ? null : getEnemyUnits.Call(group);
            if (members == null)
            {
                return false;
            }
            Vector3 center = (Vector3)groupCenter.Get(group);
            int count = Collection.Count(members);
            for (int i = 0; i < count; i++)
            {
                object enemy = Collection.At(members, i);
                if (enemy == null)
                {
                    continue;
                }
                object state = stateType.Get(enemy);
                bool loaded = stateLoaded.Equals(state);
                if (loaded ? Game.IsTrue(isAlive.Call(enemy))
                    : stateFinding.Equals(state) || stateLoading.Equals(state))
                {
                    Vector3 position = loaded ? (Vector3)getPosition.Call(enemy) : center;
                    AddTarget(Game.ToInt(getConfigId.Call(enemy)), position, !loaded);
                }
            }
            return true;
        }

        /// Read a distant group from the server's map record and the config tables.
        private void ReadMapGroup(WorldView world, GroupList list, int id)
        {
            if (!list.Fixed && !list.Random)
            {
                return;
            }
            object data = getServerData.Call(world.Map, id);
            if (data == null || !Game.IsTrue(dataActive.Get(data)) || Game.IsTrue(dataComplete.Get(data)))
            {
                return;
            }
            object sync = dataSync.Get(data);
            object config = sync == null ? null : worldTable.RowById(id, scene);
            if (config == null)
            {
                return;
            }
            string syncType = sync.GetType().FullName;
            int groupId = 0;
            if (list.Fixed && syncType == FixedGroupSync)
            {
                groupId = Game.ToInt(configExpandId.Get(config));
            }
            else if (list.Random && syncType == RandomGroupSync)
            {
                groupId = UniformResult(randomResults.Get(sync));
            }
            object group = groupId > 0 ? groupTable.RowById(groupId) : null;
            object enemies = group == null ? null : groupEnemies.Get(group);
            if (enemies == null)
            {
                return;
            }
            object visible = visibleEnemies.Get(sync);
            if (visible == null)
            {
                return;
            }
            Vector3 position = (Vector3)(Game.IsTrue(hasBornPosition.Get(data))
                ? bornPosition.Get(data)
                : configPosition.Get(config));
            int enemyCount = Collection.Count(enemies);
            int visibleCount = Collection.Count(visible);
            for (int i = 0; i < visibleCount; i++)
            {
                int slot = Game.ToInt(Collection.At(visible, i));
                if (slot >= 0 && slot < enemyCount)
                {
                    AddTarget(Game.ToInt(Collection.At(enemies, slot)), position, true);
                }
            }
        }

        /// The group id every random result agrees on, or 0 when they differ or are not rolled yet.
        private static int UniformResult(object results)
        {
            if (results == null)
            {
                return 0;
            }
            int agreed = 0;
            Cursor cursor = Collection.Values(results);
            while (cursor.MoveNext())
            {
                int value = Game.ToInt(cursor.Current);
                if (value <= 0 || (agreed != 0 && agreed != value))
                {
                    return 0;
                }
                agreed = value;
            }
            return agreed;
        }

        private void AddTarget(int enemyId, Vector3 position, bool approximate)
        {
            if (!Distance.IsUsable(position))
            {
                return;
            }
            Species species = SpeciesOfEnemy(enemyId);
            object have = species == null ? null : CapturesOf(species.Id);
            if (have == null)
            {
                return;
            }
            Target target = new Target();
            target.Species = species;
            target.Have = (int)have;
            target.Position = position;
            target.Approximate = approximate;
            scan.Found.Add(target);
        }

        private Species SpeciesOfEnemy(int enemyId)
        {
            Species species;
            if (speciesByEnemy.TryGetValue(enemyId, out species))
            {
                return species;
            }
            object row = enemyTable.RowById(enemyId);
            if (row != null && Game.IsTrue(canCatchPet.Call(row)))
            {
                int petId = Game.ToInt(getBasePetId.Call(row));
                if (petId > 0 && !speciesById.TryGetValue(petId, out species))
                {
                    species = ReadSpecies(petId);
                    speciesById[petId] = species;
                }
            }
            speciesByEnemy[enemyId] = species;
            return species;
        }

        private static Species ReadSpecies(int petId)
        {
            object row = petTable.RowById(petId);
            if (row == null)
            {
                return null;
            }
            Species species = new Species();
            species.Id = petId;
            object name = petName.Get(row);
            species.Name = name == null ? "" : name.ToString();
            species.Icon = Ui.FirstIcon(petIcon.Get(row), "UI/Icon/Pet/");
            return species;
        }

        private object CapturesOf(int petId)
        {
            object have;
            if (!scan.Progress.TryGetValue(petId, out have))
            {
                object info = getCatalogInfo.Call(scan.PetStore, petId);
                int count = Game.ToInt(item1.Get(info));
                bool open = Game.ToInt(item2.Get(info)) == CaptureGoal && count >= 0 && count < CaptureGoal;
                have = open ? (object)count : null;
                scan.Progress[petId] = have;
            }
            return have;
        }

        private List<Nearest> NearestPerSpecies(Vector3 player)
        {
            Dictionary<int, Nearest> best = new Dictionary<int, Nearest>();
            List<Nearest> result = new List<Nearest>();
            for (int i = 0; i < targets.Count; i++)
            {
                Target target = targets[i];
                double distance = Distance.Between(player, target.Position);
                if (distance > meters)
                {
                    continue;
                }
                Nearest nearest;
                if (!best.TryGetValue(target.Species.Id, out nearest))
                {
                    nearest = new Nearest();
                    best[target.Species.Id] = nearest;
                    result.Add(nearest);
                }
                else if (distance >= nearest.Distance)
                {
                    continue;
                }
                nearest.Target = target;
                nearest.Distance = distance;
            }
            // Nearest first, so stacking moves the farther label.
            result.Sort(CompareNearest);
            return result;
        }

        private static int CompareNearest(Nearest a, Nearest b)
        {
            int order = a.Distance.CompareTo(b.Distance);
            return order != 0 ? order : a.Target.Species.Id.CompareTo(b.Target.Species.Id);
        }

        private void Draw(WorldView world)
        {
            if (targets.Count == 0 || !overlay.BeginDraw())
            {
                overlay.Hide();
                return;
            }
            List<Nearest> nearest = NearestPerSpecies(world.PlayerPosition);
            for (int i = 0; i < nearest.Count; i++)
            {
                Target target = nearest[i].Target;
                float x;
                float y;
                string arrow;
                if (!overlay.Project(target.Position, out x, out y, out arrow))
                {
                    continue;
                }
                string text = arrow + target.Species.Name + " " + target.Have.ToString() + "/5 \u00b7 "
                    + (target.Approximate ? "~" : "") + Distance.Label(nearest[i].Distance) + "m";
                Marker marker = overlay.Draw(target.Species.Id, x, y, text);
                marker.SetTextColor(textColor);
                Type loader = Ui.SpriteLoaderType;
                if (marker.Icon == null && target.Species.Icon != null && loader != null
                    && clock >= marker.IconRetryAt)
                {
                    overlay.AttachIcon(marker, loader);
                    if (!Ui.LoadSprite(marker.Icon, target.Species.Icon))
                    {
                        // An image without a sprite draws as an opaque white square.
                        marker.RemoveIcon();
                        marker.IconRetryAt = clock + IconRetrySeconds;
                    }
                }
            }
            overlay.EndDraw();
            HudLog.Write("capture_book.scan",
                "targets=" + targets.Count.ToString() + " species=" + nearest.Count.ToString());
        }
    }
}
