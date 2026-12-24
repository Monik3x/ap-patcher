// Compile-time reference stubs; see UnityEngine.CoreModule.cs.
using System.Reflection;

[assembly: AssemblyVersion("0.0.0.0")]

namespace UnityEngine
{
    public enum RenderMode
    {
        ScreenSpaceOverlay = 0
    }

    public sealed class Canvas : Behaviour
    {
        public delegate void WillRenderCanvases();
        public static event WillRenderCanvases willRenderCanvases { add { } remove { } }
        public RenderMode renderMode { get { return default(RenderMode); } set { } }
        public int sortingOrder { get { return 0; } set { } }
    }
}
