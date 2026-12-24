using System;
using System.Collections;
using System.Collections.Generic;
using System.Reflection;

namespace ApPatcher.KiboHud
{
    /// Runtime lookup of game types, which this assembly never references directly.
    internal static class Game
    {
        internal const BindingFlags Declared = BindingFlags.Public | BindingFlags.NonPublic
            | BindingFlags.Static | BindingFlags.Instance | BindingFlags.DeclaredOnly;

        internal static readonly object[] NoArgs = new object[0];

        private static readonly Dictionary<string, Type> types = new Dictionary<string, Type>();

        /// Null while the type is not loaded; only successful lookups are cached.
        internal static Type FindType(string fullName)
        {
            Type found;
            if (types.TryGetValue(fullName, out found))
            {
                return found;
            }
            Assembly[] assemblies = AppDomain.CurrentDomain.GetAssemblies();
            for (int i = 0; i < assemblies.Length; i++)
            {
                found = assemblies[i].GetType(fullName, false);
                if (found != null)
                {
                    types[fullName] = found;
                    return found;
                }
            }
            return null;
        }

        internal static Type RequireType(string fullName)
        {
            Type found = FindType(fullName);
            if (found == null)
            {
                throw new InvalidOperationException("type unavailable: " + fullName);
            }
            return found;
        }

        internal static object EnumValue(string enumType, string name)
        {
            return Enum.Parse(RequireType(enumType), name);
        }

        /// Accepts any boxed integer or enum; game IDs are int in some types and uint in others.
        internal static int ToInt(object value)
        {
            return unchecked((int)Convert.ToInt64(value));
        }

        internal static bool IsTrue(object value)
        {
            return value is bool && (bool)value;
        }

        internal static bool IsFinite(float value)
        {
            return !float.IsNaN(value) && !float.IsInfinity(value);
        }

        internal static string Describe(Exception error)
        {
            while (error is TargetInvocationException && error.InnerException != null)
            {
                error = error.InnerException;
            }
            return error.GetType().Name + ": " + error.Message;
        }
    }

    /// One game method by name. Every overload is cached per target type, most derived type first, and
    /// each call uses the first one that accepts its arguments.
    internal sealed class GameMethod
    {
        private sealed class Overload
        {
            internal MethodInfo Method;
            internal Type[] Parameters;
        }

        private readonly string name;
        private readonly Dictionary<Type, List<Overload>> resolved = new Dictionary<Type, List<Overload>>();

        internal GameMethod(string name)
        {
            this.name = name;
        }

        internal object Call(object target)
        {
            return Resolve(target.GetType(), Game.NoArgs).Invoke(target, Game.NoArgs);
        }

        internal object Call(object target, params object[] args)
        {
            return Resolve(target.GetType(), args).Invoke(target, args);
        }

        internal object CallStatic(Type type, params object[] args)
        {
            return Resolve(type, args).Invoke(null, args);
        }

        /// Call a one-parameter method whose parameter is an enum this assembly cannot name.
        internal void CallEnum(object target, int value)
        {
            Type type = target.GetType();
            List<Overload> overloads = Overloads(type);
            for (int i = 0; i < overloads.Count; i++)
            {
                Type[] parameters = overloads[i].Parameters;
                if (parameters.Length == 1 && parameters[0].IsEnum)
                {
                    overloads[i].Method.Invoke(target, new object[] { Enum.ToObject(parameters[0], value) });
                    return;
                }
            }
            throw Missing(type);
        }

        private MethodInfo Resolve(Type type, object[] args)
        {
            List<Overload> overloads = Overloads(type);
            for (int i = 0; i < overloads.Count; i++)
            {
                if (Accepts(overloads[i].Parameters, args))
                {
                    return overloads[i].Method;
                }
            }
            throw Missing(type);
        }

        private List<Overload> Overloads(Type type)
        {
            List<Overload> found;
            if (resolved.TryGetValue(type, out found))
            {
                return found;
            }
            found = new List<Overload>();
            for (Type t = type; t != null; t = t.BaseType)
            {
                MethodInfo[] methods = t.GetMethods(Game.Declared);
                for (int i = 0; i < methods.Length; i++)
                {
                    if (methods[i].Name == name && !methods[i].IsGenericMethodDefinition)
                    {
                        Overload overload = new Overload();
                        overload.Method = methods[i];
                        overload.Parameters = ParameterTypes(methods[i]);
                        found.Add(overload);
                    }
                }
            }
            resolved[type] = found;
            return found;
        }

        private static Type[] ParameterTypes(MethodInfo method)
        {
            ParameterInfo[] parameters = method.GetParameters();
            Type[] result = new Type[parameters.Length];
            for (int i = 0; i < result.Length; i++)
            {
                result[i] = parameters[i].ParameterType;
            }
            return result;
        }

        private Exception Missing(Type type)
        {
            return new InvalidOperationException("missing method: " + type.FullName + "." + name);
        }

        private static bool Accepts(Type[] parameters, object[] args)
        {
            if (parameters.Length != args.Length)
            {
                return false;
            }
            for (int i = 0; i < args.Length; i++)
            {
                Type expected = parameters[i];
                bool fits = args[i] == null ? !expected.IsValueType : expected.IsInstanceOfType(args[i]);
                if (!fits)
                {
                    return false;
                }
            }
            return true;
        }
    }

    /// One field or property, whichever the target type declares under this name.
    internal sealed class GameValue
    {
        private sealed class Accessor
        {
            internal FieldInfo Field;
            internal MethodInfo Getter;
        }

        private readonly string name;
        private readonly Dictionary<Type, Accessor> resolved = new Dictionary<Type, Accessor>();

        internal GameValue(string name)
        {
            this.name = name;
        }

        internal object Get(object target)
        {
            return Read(Resolve(target.GetType()), target);
        }

        internal bool TryGet(object target, out object value)
        {
            Accessor accessor = ResolveOrNull(target.GetType());
            if (accessor == null)
            {
                value = null;
                return false;
            }
            value = Read(accessor, target);
            return true;
        }

        internal object GetStatic(Type type)
        {
            return Read(Resolve(type), null);
        }

        internal void SetField(object target, object value)
        {
            FieldInfo field = Resolve(target.GetType()).Field;
            if (field == null)
            {
                throw new InvalidOperationException("missing field: " + target.GetType().FullName + "." + name);
            }
            field.SetValue(target, value);
        }

        private static object Read(Accessor accessor, object target)
        {
            return accessor.Field != null
                ? accessor.Field.GetValue(target)
                : accessor.Getter.Invoke(target, Game.NoArgs);
        }

        private Accessor Resolve(Type type)
        {
            Accessor accessor = ResolveOrNull(type);
            if (accessor == null)
            {
                throw new InvalidOperationException("missing member: " + type.FullName + "." + name);
            }
            return accessor;
        }

        private Accessor ResolveOrNull(Type type)
        {
            Accessor accessor;
            if (resolved.TryGetValue(type, out accessor))
            {
                return accessor;
            }
            for (Type t = type; t != null; t = t.BaseType)
            {
                accessor = new Accessor();
                accessor.Field = t.GetField(name, Game.Declared);
                if (accessor.Field == null)
                {
                    accessor.Getter = t.GetMethod("get_" + name, Game.Declared, null, Type.EmptyTypes, null);
                }
                if (accessor.Field != null || accessor.Getter != null)
                {
                    resolved[type] = accessor;
                    return accessor;
                }
            }
            resolved[type] = null;
            return null;
        }
    }

    /// Game collections by their non-generic interfaces, falling back to reflection for game types
    /// that only offer the generic members.
    internal static class Collection
    {
        private static readonly GameValue count = new GameValue("Count");
        private static readonly GameValue values = new GameValue("Values");
        private static readonly GameMethod item = new GameMethod("get_Item");
        private static readonly GameMethod containsKey = new GameMethod("ContainsKey");
        private static readonly GameMethod getEnumerator = new GameMethod("GetEnumerator");

        internal static int Count(object collection)
        {
            ICollection known = collection as ICollection;
            return known != null ? known.Count : Game.ToInt(count.Get(collection));
        }

        internal static object At(object list, int index)
        {
            IList known = list as IList;
            return known != null ? known[index] : item.Call(list, index);
        }

        /// Copy of an integer id list, which may be null.
        internal static int[] Ids(object list)
        {
            int[] ids = new int[list == null ? 0 : Count(list)];
            for (int i = 0; i < ids.Length; i++)
            {
                ids[i] = Game.ToInt(At(list, i));
            }
            return ids;
        }

        /// Null when the key is absent.
        internal static object Find(object dictionary, object key)
        {
            IDictionary known = dictionary as IDictionary;
            if (known != null)
            {
                return known.Contains(key) ? known[key] : null;
            }
            return Game.IsTrue(containsKey.Call(dictionary, key)) ? item.Call(dictionary, key) : null;
        }

        internal static Cursor Values(object dictionary)
        {
            IDictionary known = dictionary as IDictionary;
            object source = known != null ? known.Values : values.Get(dictionary);
            IEnumerable enumerable = source as IEnumerable;
            return new Cursor(enumerable != null ? enumerable.GetEnumerator() : getEnumerator.Call(source));
        }
    }

    /// Enumerator that may be a boxed game struct.
    internal sealed class Cursor
    {
        private static readonly GameMethod moveNext = new GameMethod("MoveNext");
        private static readonly GameMethod getCurrent = new GameMethod("get_Current");

        private readonly object source;
        private readonly IEnumerator known;

        internal Cursor(object source)
        {
            this.source = source;
            known = source as IEnumerator;
        }

        internal bool MoveNext()
        {
            return known != null ? known.MoveNext() : Game.IsTrue(moveNext.Call(source));
        }

        internal object Current
        {
            get { return known != null ? known.Current : getCurrent.Call(source); }
        }
    }

    /// Generated config tables: `GetData` and `GetInstance` are statics on a generic base class, and
    /// a missing key yields a default row rather than null, so rows are checked by their own id.
    internal sealed class GameTable
    {
        private static readonly GameMethod getInstance = new GameMethod("GetInstance");
        private static readonly GameMethod getKeys = new GameMethod("GetKeysEnumerator");
        private static readonly GameValue id = new GameValue("id");

        private readonly string typeName;
        private readonly GameMethod getData = new GameMethod("GetData");

        internal GameTable(string name)
        {
            typeName = "Azur.Gameplay.Table." + name;
        }

        internal object Row(int key)
        {
            return getData.CallStatic(Game.RequireType(typeName), key);
        }

        /// Null when no row with this id exists.
        internal object RowById(int key)
        {
            return Checked(Row(key), key);
        }

        internal object RowById(int key, int sceneId)
        {
            return Checked(getData.CallStatic(Game.RequireType(typeName), key, sceneId), key);
        }

        internal Cursor Keys()
        {
            return new Cursor(getKeys.Call(getInstance.CallStatic(Game.RequireType(typeName), false)));
        }

        private static object Checked(object row, int key)
        {
            return row != null && Game.ToInt(id.Get(row)) == key ? row : null;
        }
    }
}
