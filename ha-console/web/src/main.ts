import { createApp } from 'vue';
import { Button, Dialog, Drawer, Input, Select, Switch, Table, TabPanel, Tabs, Tag } from 'tdesign-vue-next';
import 'tdesign-vue-next/es/style/index.css';
import App from './App.vue';
import './styles/main.css';

document.addEventListener('contextmenu', (event) => event.preventDefault());

const app = createApp(App);
[Button, Dialog, Drawer, Input, Select, Switch, Table, TabPanel, Tabs, Tag].forEach((c) => app.use(c));
app.mount('#app');
