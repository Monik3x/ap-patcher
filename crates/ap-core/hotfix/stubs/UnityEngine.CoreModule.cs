// Compile-time reference stubs. Only names and signatures matter: at runtime the game's own
// UnityEngine.CoreModule supplies every member. A type may only be declared here if the game ships
// it in this exact module (Font, for example, lives in UnityEngine.TextRenderingModule and is
// reached by reflection instead).
using System;
using System.Reflection;

[assembly: AssemblyVersion("0.0.0.0")]

namespace UnityEngine
{
    public class Object
    {
        public HideFlags hideFlags { get { return default(HideFlags); } set { } }
        public static void Destroy(Object obj) { }
        public static void DontDestroyOnLoad(Object target) { }
        public static implicit operator bool(Object exists) { return !ReferenceEquals(exists, null); }
    }

    public class Component : Object
    {
        public GameObject gameObject { get { return null; } }
        public Transform transform { get { return null; } }
    }

    public class Behaviour : Component { }

    public class Transform : Component
    {
        public void SetParent(Transform parent, bool worldPositionStays) { }
    }

    public sealed class RectTransform : Transform
    {
        public Vector2 anchorMin { get { return default(Vector2); } set { } }
        public Vector2 anchorMax { get { return default(Vector2); } set { } }
        public Vector2 anchoredPosition { get { return default(Vector2); } set { } }
        public Vector2 sizeDelta { get { return default(Vector2); } set { } }
    }

    public sealed class GameObject : Object
    {
        public GameObject(string name) { }
        public Transform transform { get { return null; } }
        public Component AddComponent(Type componentType) { return null; }
        public Component GetComponent(Type type) { return null; }
        public void SetActive(bool value) { }
    }

    [Flags]
    public enum HideFlags
    {
        None = 0,
        DontUnloadUnusedAsset = 32
    }

    public enum TextureFormat
    {
        RGBA32 = 4
    }

    public class Texture : Object { }

    public sealed class Texture2D : Texture
    {
        public Texture2D(int width, int height, TextureFormat textureFormat, bool mipChain) { }
        public void LoadRawTextureData(byte[] data) { }
        public void Apply(bool updateMipmaps, bool makeNoLongerReadable) { }
    }

    public sealed class Sprite : Object
    {
        public Texture2D texture { get { return null; } }
        public static Sprite Create(Texture2D texture, Rect rect, Vector2 pivot) { return null; }
    }

    public struct Rect
    {
        public Rect(float x, float y, float width, float height) { }
    }

    public struct Vector2
    {
        public float x;
        public float y;
        public Vector2(float x, float y) { this.x = x; this.y = y; }
    }

    public struct Vector3
    {
        public float x;
        public float y;
        public float z;
        public Vector3(float x, float y, float z) { this.x = x; this.y = y; this.z = z; }
    }

    public struct Color
    {
        public float r;
        public float g;
        public float b;
        public float a;
        public Color(float r, float g, float b, float a) { this.r = r; this.g = g; this.b = b; this.a = a; }
    }

    public sealed class Camera : Behaviour
    {
        public static Camera main { get { return null; } }
        public Vector3 WorldToViewportPoint(Vector3 position) { return default(Vector3); }
    }

    public sealed class Screen
    {
        public static int width { get { return 0; } }
        public static int height { get { return 0; } }
    }

    public sealed class Resources
    {
        public static Object GetBuiltinResource(Type type, string path) { return null; }
    }

    public class Application
    {
        public static string persistentDataPath { get { return null; } }
    }

    public class Time
    {
        public static int frameCount { get { return 0; } }
        public static float unscaledDeltaTime { get { return 0f; } }
    }

    public class Debug
    {
        public static void Log(object message) { }
    }
}
