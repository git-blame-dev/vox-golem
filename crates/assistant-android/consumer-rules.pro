-keep class dev.gitblame.voxgolem.assistant.AssistantDomainNative { *; }
-keep class dev.gitblame.voxgolem.assistant.speech.AssistantSpeechNative { *; }
-keep class dev.gitblame.voxgolem.assistant.AssistantStoreNative { *; }
-keep class dev.gitblame.voxgolem.assistant.runtime.AssistantProviderNative { *; }
-keep interface dev.gitblame.voxgolem.assistant.runtime.ProviderDeltaCallback { *; }
-keepclassmembers class * implements dev.gitblame.voxgolem.assistant.runtime.ProviderDeltaCallback {
    public void onReady();
    public void onRequestDispatched();
    public void onDelta(java.lang.String);
    public void onStatus(java.lang.String);
    public void onFirstText(long);
    public dev.gitblame.voxgolem.assistant.runtime.AssistantTextFolder textFolder();
}

-keep class dev.gitblame.voxgolem.assistant.speech.SpeechSelectionNative { *; }

-keep interface dev.gitblame.voxgolem.assistant.runtime.AssistantTextFolder { *; }
-keepclassmembers class * implements dev.gitblame.voxgolem.assistant.runtime.AssistantTextFolder {
    public java.lang.String read(java.lang.String);
    public java.lang.String replace(java.lang.String,java.lang.String,java.lang.String);
    public java.lang.String agentsDocument();
    public java.lang.String grantKey();
    public java.lang.String timestamp();
}
